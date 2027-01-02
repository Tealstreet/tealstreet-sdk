//! Typed exchange state plus change tracking. Once per flush the engine drains
//! the changes with [`Store::take_pending`] and writes them into the flush
//! frame with [`Store::write`].
use crate::fence::{Epoch, Stamp};
#[cfg(not(target_arch = "wasm32"))]
use crate::model::FilledStopGroup;
use crate::model::{
    Balance, CoinBalance, CurrencyBalance, Loaded, MarginType, Market, Order, OrderStatus,
    Position, SecondPosition, StopTriggerType, Ticker,
};
#[cfg(any(test, feature = "product-semantics"))]
use crate::model::{DerivativeProduct, InstrumentClassification, PositionGreeks, ProductKind};
#[cfg(feature = "prediction")]
use crate::model::{PredictionHolding, PredictionMarket};
use crate::order_read_cover::{Covers, OrderReadMark, OrderReadScope};
#[cfg(test)]
use crate::wire::market_flag;
use crate::wire::{self, FrameWriter, loaded_flag, section};
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

/// Captured provider rows retain receive time, so snapshots do not freshen their age.
type PublicMessageStats = std::collections::BTreeMap<(u8, String), (bool, bool, Option<f64>)>;

/// Each imported column owns its value (including absence) until its inputs
/// change. A size update must not discard independent native PnL evidence.
#[derive(Clone, Copy, Default)]
struct PositionNativeExtras {
    values: [Option<f64>; 2],
    imported: [bool; 2],
}

impl PositionNativeExtras {
    fn update(&mut self, position: &mut Position, update: impl FnOnce(&mut Position)) {
        // Venue-owned rows have no imported evidence to invalidate.
        let before = self
            .imported
            .iter()
            .any(|&imported| imported)
            .then(|| position.clone());
        update(position);
        if let Some(before) = before {
            let same_row = before.id == position.id && before.symbol == position.symbol;
            // Both sizing inputs matter: which one supplied the native quantity
            // depends on the producer's units/catalogue, not the receiver's.
            self.imported[0] &= same_row
                && before.contracts.to_bits() == position.contracts.to_bits()
                && before.notional.to_bits() == position.notional.to_bits();
            self.imported[1] &=
                same_row && before.unrealized_pnl.to_bits() == position.unrealized_pnl.to_bits();
        }
    }
}

/// Whether a positions list that is `complete`, or misses only `except`
/// ([`Store::positions_complete_except`]), shows every position on a listed `market` (TEAL-1258).
pub fn positions_cover(complete: bool, except: &[Box<str>], market: Option<&Market>) -> bool {
    let misses = |market: &Market| {
        let mut names = except.iter();
        names.any(|name| **name == *market.symbol || **name == *market.id)
    };
    complete || !except.is_empty() && market.is_some_and(|market| !misses(market))
}

/// Most symbols a position list may miss and still say so by name: they travel with every STATUS.
pub(crate) const MAX_POSITIONS_EXCEPT: usize = 64;

/// When the reads behind the positions list were asked for. A venue may build one list from several reads and commit
/// it as another lands, so a proof is as old as the oldest request that landed since the last one.
#[derive(Debug)]
struct PositionsAsked {
    /// The request whose response is being handled. A proof outside one, from a stream, has no date.
    landing: Option<f64>,
    oldest: f64,
    /// The oldest since each part of the account was last listed; gaps in the stream do not reset it.
    parts: Vec<(Box<str>, f64)>,
    /// The same for a part never listed.
    first: f64,
    proven: Option<f64>,
    #[cfg(not(target_arch = "wasm32"))]
    undated: u64,
}

impl Default for PositionsAsked {
    fn default() -> Self {
        Self {
            landing: None,
            oldest: f64::INFINITY,
            parts: Vec::new(),
            first: f64::INFINITY,
            proven: None,
            #[cfg(not(target_arch = "wasm32"))]
            undated: 0,
        }
    }
}

impl PositionsAsked {
    /// When the list landing now was asked for, or earlier; None for a stream's.
    fn asked(&self) -> Option<f64> {
        self.landing.map(|sent| self.oldest.min(sent))
    }

    fn landed(&mut self, sent: Option<f64>) {
        self.landing = sent;
        let sent = sent.unwrap_or(f64::INFINITY);
        self.oldest = self.oldest.min(sent);
        self.first = self.first.min(sent);
        for (_, oldest) in &mut self.parts {
            *oldest = oldest.min(sent);
        }
    }

    /// `part` is listed now: when the oldest read behind it was asked for, infinity for a streamed one.
    fn listed(&mut self, part: &str) -> f64 {
        let oldest = match self.parts.iter_mut().find(|(known, _)| **known == *part) {
            Some((_, oldest)) => std::mem::replace(oldest, f64::INFINITY),
            None => {
                self.parts.push((part.into(), f64::INFINITY));
                self.first
            }
        };
        if self.landing.is_none() {
            f64::INFINITY
        } else {
            oldest
        }
    }

    fn proved(&mut self) {
        let asked = self.asked();
        if asked.is_some() {
            self.proven = asked;
            self.oldest = f64::INFINITY;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if asked.is_none() {
            self.undated += 1;
        }
    }
}

/// A moment no older positions list can speak for: a gap in the private stream, or a market listed.
struct PositionsGap {
    at: f64,
    /// The parts of the account whose last list was asked for since, or streamed.
    listed: Vec<Box<str>>,
}

impl PositionsGap {
    fn new(at: f64) -> Self {
        Self {
            at,
            listed: Vec::new(),
        }
    }

    /// `part` was listed by reads asked for at `asked` or later: whether any part's list is still older.
    fn outlives(&mut self, part: &str, asked: f64, account: &[&str]) -> bool {
        self.listed.retain(|known| **known != *part);
        if asked >= self.at {
            self.listed.push(part.into());
        }
        account
            .iter()
            .any(|part| !self.listed.iter().any(|known| **known == **part))
    }
}

/// A row's last report of a bid, ask or last. None counts while `at` is -inf.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug)]
struct Quoted {
    at: f64,
    from: Option<crate::SocketId>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for Quoted {
    fn default() -> Self {
        Self {
            at: f64::NEG_INFINITY,
            from: None,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Quoted {
    /// Reported again; a read keeps the connection that is known to bring the coin.
    fn again(self, at: f64, source: QuoteSource) -> Self {
        let from = match source {
            QuoteSource::Ended => return Self::default(),
            QuoteSource::Read => self.from,
            QuoteSource::Socket(socket) => Some(socket),
        };
        Self { at, from }
    }
}

/// Where the prices being applied come from.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuoteSource {
    /// A read, or anything else that is no message of a connection.
    #[default]
    Read,
    Socket(crate::SocketId),
    /// A connection that is over already: what it still brings is never current.
    Ended,
}

/// A bid, ask or last this row has, of those in `mask` (bits 0, 1 and 2 of `TICKER_FIELDS`). Zero
/// stands for none.
#[cfg(not(target_arch = "wasm32"))]
fn has_quote(row: &Ticker, mask: u16) -> bool {
    let quotes = [row.bid, row.ask, row.last];
    (quotes.iter().enumerate())
        .any(|(bit, price)| mask & (1 << bit) != 0 && price.is_finite() && *price > 0.0)
}

#[derive(Default)]
pub struct Store {
    markets: Vec<Market>,
    quantity_units: u32,
    #[cfg(any(test, feature = "product-semantics"))]
    instrument_classifications: Option<Vec<InstrumentClassification>>,
    #[cfg(any(test, feature = "underlying-tokens"))]
    underlying_tokens: Option<Vec<crate::model::UnderlyingToken>>,
    #[cfg(any(test, feature = "product-semantics"))]
    derivative_products: Option<Vec<DerivativeProduct>>,
    #[cfg(any(test, feature = "product-semantics"))]
    position_greeks: Option<Vec<PositionGreeks>>,
    #[cfg(feature = "prediction")]
    prediction_markets: Option<Vec<PredictionMarket>>,
    #[cfg(feature = "prediction")]
    prediction_holdings: Option<Vec<PredictionHolding>>,
    market_by_symbol: HashMap<Box<str>, u32>,
    market_by_id: HashMap<Box<str>, u32>,
    tickers: Vec<Ticker>,
    #[cfg(feature = "option-ticker-stream")]
    option_tickers: std::collections::BTreeMap<u32, crate::option_chains::TickerOption>,
    ticker_revision: u64,
    /// `ticker_revision` when each row last changed, and when the table was last replaced.
    ticker_row_revisions: Vec<u64>,
    ticker_table_revision: u64,
    /// Advances with every change to the markets or their metadata.
    catalogue_revision: u64,
    ticker_by_symbol: HashMap<Box<str>, u32>,
    orders: Vec<Order>,
    #[cfg(not(target_arch = "wasm32"))]
    filled_stop_groups: Option<Arc<VecDeque<FilledStopGroup>>>,
    /// `account_orders_listed_at`.
    #[cfg(not(target_arch = "wasm32"))]
    orders_listed_at: Option<f64>,
    /// Only a venue whose grid stops can expire keeps this (Hyperliquid).
    #[cfg(not(target_arch = "wasm32"))]
    pub exchange_time: crate::model::ExchangeTime,
    /// Broad late-ACK fence: every row change advances it. Kept separate from
    /// the snapshot fence by docs/plans/RUST_ORDER_FENCE_DOMAINS.md.
    orders_revision: u64,
    /// Open rows a snapshot dropped and nothing has shown since, oldest first, with
    /// when: the order may still rest, so a cancel by its id can still name its symbol.
    lost_orders: VecDeque<(f64, Order)>,
    /// Orders with a fill whose row has left the list, or that a fill named, newest last: the number
    /// of the note, the order and how much of it had filled at least.
    filled_orders: VecDeque<(u64, String, f64)>,
    filled_notes: u64,
    /// Rows cleared by reset, pending an authoritative ORDERS section. Separate
    /// from confirmed losses so an unreadable snapshot cannot evict their copies.
    reset_orders: VecDeque<(f64, Order)>,
    /// A missing copy may have been a native algo's sibling. Keep that uncertainty
    /// through the copy retention window, without retaining unbounded evicted IDs.
    lost_order_evicted_at: Option<f64>,
    visible_cancel_orders: HashMap<crate::CommandId, Order>,
    /// Selective read fence: only `invalidate_order_snapshots` advances it.
    order_snapshot_epoch: Epoch,
    /// Which read the rows are as fresh as, and which reads may replace them.
    read_covers: Covers,
    /// While `loaded.orders_stale`: when the stream closed or reopened, and the parts of the
    /// account listed by reads sent since.
    orders_gap: (f64, Vec<Box<str>>),
    /// While `loaded.orders_stale`: the only symbols it is stale for, each with a working order
    /// the SDK can't read. Empty while stale means the whole account (TEAL-992).
    orders_stale_symbols: Vec<Box<str>>,
    /// Advances on every loss of order freshness, which moves no row and so no `orders_revision`.
    orders_freshness: u64,
    #[cfg(feature = "repair-mutations")]
    snapshot_begins: u64,
    positions: Vec<Position>,
    /// Parallel to positions. Frame-fed metadata is authoritative, including
    /// absent values; venue-owned rows compute their metadata at output time.
    position_native_extras: Vec<PositionNativeExtras>,
    /// Ids a reset cleared, in their order, until the next list takes their places.
    reset_position_ids: Vec<String>,
    position_ids: bool,
    positions_asked: PositionsAsked,
    /// `positions_complete_except`: the venue's names, sorted, none of them a listed market.
    positions_except: Vec<Box<str>>,
    positions_gap: Option<PositionsGap>,
    /// Since a market was listed: a name an older list gives may be that market's.
    markets_listed: Option<PositionsGap>,
    /// `set_no_positions`: a gap hides nothing.
    no_positions: bool,
    /// When the private stream last closed or reopened, until a whole read of the currency
    /// balances asked for since lands (`currency_balances_read`).
    currencies_gap: Option<f64>,
    balance: Balance,
    request_stats: [u32; 5],
    public_message_stats: Option<PublicMessageStats>,
    balance_info_json: Option<String>,
    coin_balances: Option<Vec<CoinBalance>>,
    currency_balances: Option<Vec<CurrencyBalance>>,
    /// Stable symbols retain account settings across market replacement/delisting.
    settings: HashMap<Box<str>, MarketSetting>,
    #[cfg(feature = "metadata-freshness")]
    metadata: Option<Box<crate::metadata::State>>,
    hedged: bool,
    unified_account: bool,
    second_positions: Vec<SecondPosition>,
    loaded: Loaded,
    latency: Option<f64>,
    changes: Changes,
    rejected_empty_catalogue: bool,
    /// Changed-field bits per ticker, in [`TICKER_FIELDS`] order.
    ticker_masks: Vec<u16>,
    /// Host time each row's last, mark and index price was last observed: changed,
    /// or explicitly reported unchanged by its venue. -inf before any data.
    ticker_seen_at: Vec<[f64; 3]>,
    /// Slots of `ticker_seen_at` observed since a frame last carried them.
    ticker_untold: Vec<u8>,
    /// When, and by which connection, each row's bid, ask or last was last reported.
    #[cfg(not(target_arch = "wasm32"))]
    ticker_quotes: Vec<Quoted>,
    #[cfg(not(target_arch = "wasm32"))]
    quotes_from: QuoteSource,
    #[cfg(not(target_arch = "wasm32"))]
    quote_news: u64,
    #[cfg(all(not(target_arch = "wasm32"), any(test, feature = "test-support")))]
    quote_passes: u64,
    /// When `TICKER_REFERENCES` was last written, on the engine's host clock.
    references_sent_at: Option<f64>,
    /// Source-domain provenance, never the local protective-veto receipt clock.
    ticker_observed_at: Vec<[f64; 3]>,
    pub(crate) export_ticker_observations: bool,
    /// Frame-fed: the tickers the data source streams; `None` until it narrows them.
    #[cfg(feature = "command-ticker-interest")]
    source_streams: Option<std::collections::BTreeSet<String>>,
    /// The engine's current host time, set at each entry, so rows can be dated.
    clock: f64,
    dirty_tickers: Vec<u32>,
    ticker_deltas_spare: Vec<(u32, u16)>,
    /// Symbols whose ticker deliveries a host counts, each with what arrived since the
    /// last frame: nothing, or whether any of it reported last.
    ticker_receipts: HashMap<Box<str>, Option<bool>>,
    /// Funded base assets awaiting valuation; live data may add their rows after the seed.
    wanted_ticker_bases: HashSet<String>,
}

/// Linear admission authority for one logical order read, including all pages.
/// It cannot be cloned or serialized; only its issuing Store can consume it.
#[derive(Debug)]
pub struct OrderSnapshotToken(
    Stamp,
    /// Order of `begin_orders_snapshot` calls, for repair retirement proofs.
    #[cfg(feature = "repair-mutations")]
    pub(crate) u64,
);

/// How many dropped open rows [`Store::lost_order`] keeps, and for how long.
const LOST_ORDERS_KEPT: usize = 64;
const LOST_ORDER_KEPT_MS: f64 = 24. * 3600. * 1000.;

/// Packed ticker delta field order; matches `TICKER_FIELDS` in
/// `sdk-rs/hosts/wasm/js/wire.mjs`.
pub const TICKER_FIELDS: [&str; 12] = [
    "bid",
    "ask",
    "last",
    "mark",
    "index",
    "percentage",
    "openInterest",
    "fundingRate",
    "fundingTime",
    "volume",
    "quoteVolume",
    "midPrice",
];

#[cfg(feature = "option-ticker-stream")]
const OPTION_TICKER_DIRTY: u16 = 1 << 15;

fn ticker_values(t: &Ticker) -> [f64; 12] {
    [
        t.bid,
        t.ask,
        t.last,
        t.mark,
        t.index,
        t.percentage,
        t.open_interest,
        t.funding_rate,
        t.funding_time,
        t.volume,
        t.quote_volume,
        t.mid_price.unwrap_or(f64::NAN),
    ]
}

/// The account's leverage and margin type on one market.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MarketSetting {
    pub leverage: f64,
    pub margin_type: Option<MarginType>,
    pub buy_leverage: Option<f64>,
    pub sell_leverage: Option<f64>,
}

impl Default for MarketSetting {
    fn default() -> Self {
        Self {
            leverage: f64::NAN,
            margin_type: None,
            buy_leverage: None,
            sell_leverage: None,
        }
    }
}

#[derive(Default)]
struct Changes {
    markets: bool,
    tickers_replaced: bool,
    orders: bool,
    positions: bool,
    balance: bool,
    settings: bool,
    status: bool,
}

/// The changes drained for one frame.
#[derive(Default)]
pub struct Pending {
    changes: Changes,
    /// `(ticker index, changed-field mask)`.
    ticker_deltas: Vec<(u32, u16)>,
    /// `(ticker index, last was reported)` per watched row the venue delivered.
    ticker_receipts: Vec<(u32, bool)>,
    /// `(ticker index, last/mark/index ages)`: seen again, and not in `ticker_deltas`.
    ticker_references: Vec<(u32, [f64; 3])>,
}

/// How far a consumer that keeps its own copy of a [`Store`] has read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadMark {
    catalogue: u64,
    tickers: u64,
    ticker_rows: usize,
}

/// Order `rows` so one whose id is already in `places` stays there; new ones follow as given.
fn keep_places<'a, T>(rows: &mut [T], id: fn(&T) -> &str, places: impl Iterator<Item = &'a str>) {
    if rows.len() < 2 {
        return;
    }
    let mut ranks = HashMap::new();
    for (rank, id) in places.enumerate() {
        ranks.entry(id).or_insert(rank);
    }
    rows.sort_by_cached_key(|row| ranks.get(id(row)).copied().unwrap_or(usize::MAX));
}

impl Store {
    pub fn read_mark(&self) -> ReadMark {
        ReadMark {
            catalogue: self.catalogue_revision,
            tickers: self.ticker_revision,
            ticker_rows: self.tickers.len(),
        }
    }

    /// Whether the markets or their metadata changed since `mark`.
    pub fn catalogue_changed_since(&self, mark: ReadMark) -> bool {
        self.catalogue_revision != mark.catalogue
    }

    /// The rows changed or added since `mark`, and whether they are the whole
    /// table: nothing was read before, or it was replaced since.
    pub fn tickers_since(&self, mark: Option<ReadMark>) -> (bool, Vec<Ticker>) {
        let (since, read) = match mark {
            Some(mark) if self.ticker_table_revision <= mark.tickers => {
                (Some(mark.tickers), mark.ticker_rows)
            }
            _ => (None, 0),
        };
        let mut rows = Vec::new();
        if since != Some(self.ticker_revision) || read != self.tickers.len() {
            for (index, ticker) in self.tickers.iter().enumerate() {
                if (index >= read || Some(self.ticker_row_revisions[index]) > since)
                    // Of duplicate symbols only the last row is the symbol's ticker.
                    && self.ticker_index(&ticker.symbol) == Some(index as u32)
                {
                    rows.push(ticker.clone());
                }
            }
        }
        (since.is_none(), rows)
    }

    fn catalogue_changed(&mut self) {
        self.catalogue_revision += 1;
        self.changes.markets = true;
    }

    /// A venue rule read by `Venue::order_minimum` changed while the markets did not.
    /// Readers of `catalogue_changed_since` read again; no MARKETS frame is due.
    pub fn order_minimums_changed(&mut self) {
        self.catalogue_revision += 1;
    }

    /// Every market's quantity convention, written into its MARKETS flags.
    pub fn set_quantity_units(&mut self, units: crate::QuantityUnits) {
        self.quantity_units = units as u32;
    }

    pub fn markets(&self) -> &[Market] {
        &self.markets
    }

    pub fn market(&self, symbol: &str) -> Option<&Market> {
        self.market_by_symbol
            .get(symbol)
            .map(|&index| &self.markets[index as usize])
    }

    /// The market's row in the most recent `MARKETS` frame section.
    pub fn market_index(&self, symbol: &str) -> Option<u32> {
        self.market_by_symbol.get(symbol).copied()
    }

    pub fn market_index_by_id(&self, id: &str) -> Option<u32> {
        self.market_by_id.get(id).copied()
    }

    pub fn market_by_id(&self, id: &str) -> Option<&Market> {
        self.market_by_id
            .get(id)
            .map(|&index| &self.markets[index as usize])
    }

    /// An empty catalogue is never authoritative: a venue outage can answer an
    /// empty list, which would otherwise mark markets loaded and wipe the
    /// previous catalogue. The engine reports each rejection as a warning.
    pub fn set_markets(&mut self, mut markets: Vec<Market>) {
        for market in &mut markets {
            crate::market_output::prepare(market, self.quantity_units);
        }
        if markets.is_empty() {
            self.rejected_empty_catalogue = true;
            return;
        }
        // Completed snapshots no longer need the streaming parser's growth room.
        // Release it before allocating the retained lookup tables and UI frames.
        markets.shrink_to_fit();
        let reindexed = self.markets.len() != markets.len()
            || self
                .markets
                .iter()
                .zip(&markets)
                .any(|(old, new)| old.symbol != new.symbol || old.id != new.id);
        // The missing position may be on a market listed only now, whatever name it went by.
        if markets
            .iter()
            .any(|market| !self.market_by_symbol.contains_key(&*market.symbol))
        {
            if !self.positions_except.is_empty() {
                self.invalidate_positions();
            }
            // A read sent within this same instant may have gone out before the listing.
            if !self.markets.is_empty() {
                self.markets_listed = Some(PositionsGap::new(self.clock.next_up()));
            }
        }
        self.market_by_symbol = markets
            .iter()
            .enumerate()
            .map(|(index, market)| (market.symbol.clone().into_boxed_str(), index as u32))
            .collect();
        self.market_by_id = markets
            .iter()
            .enumerate()
            .map(|(index, market)| (market.id.clone().into_boxed_str(), index as u32))
            .collect();
        self.markets = markets;
        #[cfg(any(test, feature = "product-semantics"))]
        {
            self.instrument_classifications = None;
            self.derivative_products = None;
        }
        #[cfg(any(test, feature = "underlying-tokens"))]
        {
            self.underlying_tokens = None;
        }
        #[cfg(feature = "prediction")]
        {
            let had_prediction_markets = self.prediction_markets.take().is_some();
            if self.prediction_holdings.take().is_some() || had_prediction_markets {
                self.changes.positions = true;
            }
        }
        self.catalogue_changed();
        if reindexed {
            self.changes.tickers_replaced |= !self.tickers.is_empty();
            self.changes.orders |= !self.orders.is_empty();
            self.changes.positions |= !self.positions.is_empty();
            self.changes.settings |= !self.settings.is_empty();
        }
        self.set_loaded(|loaded| loaded.markets = true);
    }

    pub(crate) fn take_rejected_empty_catalogue(&mut self) -> bool {
        std::mem::take(&mut self.rejected_empty_catalogue)
    }

    pub(crate) fn rejected_empty_catalogue(&self) -> bool {
        self.rejected_empty_catalogue
    }

    pub(crate) fn markets_pending(&self) -> bool {
        self.changes.markets
    }

    #[cfg(any(test, feature = "product-semantics"))]
    pub fn instrument_classifications(&self) -> Option<&[InstrumentClassification]> {
        self.instrument_classifications.as_deref()
    }

    /// Replace labels after `set_markets`; indices belong to that snapshot.
    #[cfg(any(test, feature = "product-semantics"))]
    pub fn set_instrument_classifications(
        &mut self,
        classifications: Vec<InstrumentClassification>,
    ) {
        if self.instrument_classifications.as_ref() != Some(&classifications) {
            self.instrument_classifications = Some(classifications);
            self.catalogue_changed();
        }
    }

    #[cfg(any(test, feature = "underlying-tokens"))]
    pub fn underlying_tokens(&self) -> Option<&[crate::model::UnderlyingToken]> {
        self.underlying_tokens.as_deref()
    }

    /// Replace underlying tokens after `set_markets`; indices belong to that snapshot.
    #[cfg(any(test, feature = "underlying-tokens"))]
    pub fn set_underlying_tokens(&mut self, tokens: Vec<crate::model::UnderlyingToken>) {
        if self.underlying_tokens.as_ref() != Some(&tokens) {
            self.underlying_tokens = Some(tokens);
            self.catalogue_changed();
        }
    }

    #[cfg(any(test, feature = "product-semantics"))]
    pub fn derivative_products(&self) -> Option<&[DerivativeProduct]> {
        self.derivative_products.as_deref()
    }

    /// The symbol's derivative terms name a call or a put.
    #[cfg(any(test, feature = "product-semantics"))]
    pub fn is_option_market(&self, symbol: &str) -> bool {
        let Some(&market) = self.market_by_symbol.get(symbol) else {
            return false;
        };
        self.derivative_products.as_ref().is_some_and(|products| {
            products.iter().any(|product| {
                product.market == market
                    && matches!(
                        product.kind,
                        crate::model::ProductKind::Call | crate::model::ProductKind::Put
                    )
            })
        })
    }

    #[cfg(any(test, feature = "product-semantics"))]
    pub fn set_derivative_products(&mut self, products: Vec<DerivativeProduct>) {
        if self.derivative_products.as_ref() != Some(&products) {
            self.derivative_products = Some(products);
            self.catalogue_changed();
        }
    }

    #[cfg(any(test, feature = "product-semantics"))]
    pub fn position_greeks(&self) -> Option<&[PositionGreeks]> {
        self.position_greeks.as_deref()
    }

    #[cfg(any(test, feature = "product-semantics"))]
    pub fn set_position_greeks(&mut self, greeks: Vec<PositionGreeks>) {
        if self.position_greeks.as_ref() != Some(&greeks) {
            self.position_greeks = Some(greeks);
            self.prune_position_greeks();
            // Greeks reference exact venue IDs, including positions without a mode.
            if self
                .position_greeks
                .as_ref()
                .is_some_and(|rows| !rows.is_empty())
            {
                self.retain_position_ids();
            }
            self.changes.positions = true;
        }
    }

    #[cfg(any(test, feature = "product-semantics"))]
    fn prune_position_greeks(&mut self) {
        if let Some(rows) = &mut self.position_greeks {
            rows.retain(|row| {
                self.positions
                    .iter()
                    .any(|position| position.id == row.position_id)
            });
        }
    }

    #[cfg(feature = "prediction")]
    pub fn prediction_markets(&self) -> Option<&[PredictionMarket]> {
        self.prediction_markets.as_deref()
    }

    /// Replace metadata after `set_markets`; table indices belong to that snapshot.
    #[cfg(feature = "prediction")]
    pub fn set_prediction_markets(&mut self, markets: Vec<PredictionMarket>) {
        if self.prediction_markets.as_ref() != Some(&markets) {
            self.prediction_markets = Some(markets);
            self.catalogue_changed();
            // Existing holdings derive condition identity from their market metadata.
            if !self.positions.is_empty() {
                self.changes.positions = true;
            }
        }
    }

    #[cfg(feature = "prediction")]
    pub fn prediction_holdings(&self) -> Option<&[PredictionHolding]> {
        self.prediction_holdings.as_deref()
    }

    /// Replace settlement flags after an authoritative position snapshot.
    #[cfg(feature = "prediction")]
    pub fn set_prediction_holdings(&mut self, holdings: Vec<PredictionHolding>) {
        if self.prediction_holdings.as_ref() != Some(&holdings) {
            self.prediction_holdings = Some(holdings);
            self.changes.positions = true;
        }
    }

    pub fn tickers(&self) -> &[Ticker] {
        &self.tickers
    }

    pub fn ticker(&self, symbol: &str) -> Option<&Ticker> {
        self.ticker_index(symbol)
            .map(|index| &self.tickers[index as usize])
    }

    /// Replace the ticker table. A surviving symbol's last, mark or index price keeps
    /// its seen and observed times while its value is unchanged (AGT-55): rediscovery
    /// carries old rows, and re-dating them would pass a stale price as fresh.
    pub fn set_tickers(&mut self, mut tickers: Vec<Ticker>) {
        #[cfg(feature = "option-ticker-stream")]
        self.option_tickers.clear();
        tickers.shrink_to_fit();
        self.ticker_revision = self.ticker_revision.wrapping_add(1);
        let previous = std::mem::replace(&mut self.tickers, tickers);
        let previous_index = std::mem::take(&mut self.ticker_by_symbol);
        let previous_seen = std::mem::take(&mut self.ticker_seen_at);
        let previous_observed = std::mem::take(&mut self.ticker_observed_at);
        let previous_untold = std::mem::take(&mut self.ticker_untold);
        #[cfg(not(target_arch = "wasm32"))]
        let previous_quotes = std::mem::take(&mut self.ticker_quotes);
        // Input-order insertion keeps the last duplicate as the lookup winner.
        // Rebuilding releases obsolete keys and capacity after replacement.
        self.ticker_by_symbol = self
            .tickers
            .iter()
            .enumerate()
            .map(|(index, ticker)| (ticker.symbol.as_str().into(), index as u32))
            .collect();
        let clock = self.clock;
        // As the reference prices below: a row carried over unchanged is no newer for it.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let quotes = |ticker: &Ticker| [ticker.bid, ticker.ask, ticker.last].map(f64::to_bits);
            self.ticker_quotes = (self.tickers.iter())
                .map(|ticker| {
                    let old = (previous_index.get(ticker.symbol.as_str())).map(|old| *old as usize);
                    let row = old.and_then(|old| previous.get(old));
                    let quoted = old.and_then(|old| previous_quotes.get(old).copied());
                    match (row, quoted) {
                        _ if !has_quote(ticker, 0b111) => Quoted::default(),
                        (Some(row), Some(quoted)) if quotes(row) == quotes(ticker) => quoted,
                        (_, quoted) => quoted.unwrap_or_default().again(clock, self.quotes_from),
                    }
                })
                .collect();
        }
        let ((seen, observed), untold) = self
            .tickers
            .iter()
            .map(|ticker| {
                let mut times = ([clock; 3], [clock; 3]);
                let mut untold = 0;
                let Some(&old) = previous_index.get(ticker.symbol.as_str()) else {
                    return (times, untold);
                };
                let old = old as usize;
                let (Some(row), Some(seen), Some(observed)) = (
                    previous.get(old),
                    previous_seen.get(old),
                    previous_observed.get(old),
                ) else {
                    return (times, untold);
                };
                let values = [
                    (ticker.last, row.last),
                    (ticker.mark, row.mark),
                    (ticker.index, row.index),
                ];
                for (slot, (value, before)) in values.into_iter().enumerate() {
                    if value.to_bits() == before.to_bits() {
                        times.0[slot] = seen[slot];
                        times.1[slot] = observed[slot];
                        untold |= previous_untold[old] & (1 << slot);
                    }
                }
                (times, untold)
            })
            .unzip();
        self.ticker_seen_at = seen;
        self.ticker_observed_at = observed;
        self.ticker_untold = untold;
        self.changes.tickers_replaced = true;
        self.ticker_masks = vec![0; self.tickers.len()];
        self.ticker_table_revision = self.ticker_revision;
        self.ticker_row_revisions = vec![self.ticker_revision; self.tickers.len()];
        self.dirty_tickers.clear();
        self.set_loaded(|loaded| loaded.tickers = true);
    }

    /// The engine's host time, for dating ticker changes.
    pub(crate) fn set_clock(&mut self, now: f64) {
        if now.is_finite() {
            self.clock = now;
        }
    }

    /// When this symbol's `reference` price was last observed, on the engine's host clock.
    pub fn reference_seen_at(&self, symbol: &str, reference: StopTriggerType) -> Option<f64> {
        let slot = match reference {
            StopTriggerType::LastPrice => 0,
            StopTriggerType::MarkPrice => 1,
            StopTriggerType::IndexPrice => 2,
        };
        self.ticker_index(symbol)
            .and_then(|index| self.ticker_seen_at.get(index as usize))
            .map(|seen| seen[slot])
    }

    /// When this symbol's bid, ask or last price was last reported, on the engine's host clock;
    /// -inf while it has none, or none since the connection that brought it ended.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn quoted_at(&self, symbol: &str) -> Option<f64> {
        let index = self.ticker_index(symbol)?;
        self.ticker_quotes
            .get(index as usize)
            .map(|quoted| quoted.at)
    }

    /// Where the prices reported from now on come from.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn quotes_come_from(&mut self, source: QuoteSource) {
        self.quotes_from = source;
    }

    /// `socket` brought prices and ended, or went silent. They stay to be shown, but each counts as unheard until
    /// the exchange reports it again, also unchanged, however long that takes. So does one that
    /// came by a read, as which connection keeps it current is not known. A coin another
    /// connection brought stays current.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn quotes_ended(&mut self, socket: crate::SocketId) {
        let revision = self.ticker_revision.wrapping_add(1);
        let mut any = false;
        for (quoted, row) in (self.ticker_quotes.iter_mut()).zip(&mut self.ticker_row_revisions) {
            if quoted.at.is_finite() && quoted.from.is_none_or(|from| from == socket) {
                *quoted = Quoted::default();
                *row = revision;
                any = true;
            }
        }
        if any {
            self.ticker_revision = revision;
            self.quote_news += 1;
        }
    }

    /// Counts what no frame tells: prices that ended with their connection, and unchanged ones
    /// heard again. A host whose algos read this store tells them when it moved.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn quote_news(&self) -> u64 {
        self.quote_news
    }

    /// Whether `symbol` has no price since the connection that brought its last one ended.
    pub fn awaits_quote(&self, _symbol: &str) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return (self.ticker_index(_symbol)).is_some_and(|index| self.quote_unheard(index));
        #[cfg(target_arch = "wasm32")]
        false
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn quote_unheard(&self, index: u32) -> bool {
        (self.ticker_quotes.get(index as usize)).is_some_and(|quoted| !quoted.at.is_finite())
    }

    /// How often an update ran a second time to see which prices it writes.
    #[cfg(all(not(target_arch = "wasm32"), any(test, feature = "test-support")))]
    pub fn quote_passes(&self) -> u64 {
        self.quote_passes
    }

    // Bits 0, 1 and 2 of `TICKER_FIELDS` are bid, ask and last. A price repeated `unchanged` is
    // dated only while its row is unheard, which is news to whoever waits for a current one: the
    // row then counts as changed for `tickers_since`. After that it says nothing new.
    #[cfg(not(target_arch = "wasm32"))]
    fn mark_quoted(&mut self, index: u32, mask: u16, unchanged: bool) {
        if mask & 0b111 == 0 || unchanged && !self.quote_unheard(index) {
            return;
        }
        let Some(row) = self.tickers.get(index as usize) else {
            return;
        };
        if !has_quote(row, mask) || self.quotes_from == QuoteSource::Ended {
            // A side that is now empty says nothing of the others.
            if !unchanged && (self.quotes_from == QuoteSource::Ended || !has_quote(row, 0b111)) {
                self.ticker_quotes[index as usize] = Quoted::default();
            }
            return;
        }
        if let Some(quoted) = self.ticker_quotes.get_mut(index as usize) {
            *quoted = quoted.again(self.clock, self.quotes_from);
        }
        if unchanged {
            self.quote_news += 1;
            self.ticker_revision = self.ticker_revision.wrapping_add(1);
            self.ticker_row_revisions[index as usize] = self.ticker_revision;
        }
    }

    /// A venue message reported these fields (`TICKER_FIELDS` bits) for `symbol`,
    /// changed or not; delta omissions are not observations.
    pub fn observe_ticker_fields(&mut self, symbol: &str, mask: u16) {
        if let Some(index) = self.ticker_index(symbol) {
            self.note_ticker_receipt(index, mask);
            #[cfg(not(target_arch = "wasm32"))]
            self.mark_quoted(index, mask, true);
            self.mark_references_seen(index, mask);
            self.mark_observations_seen(index, mask);
        }
    }

    /// Count ticker deliveries for exactly these symbols from now on.
    pub(crate) fn set_ticker_receipts(&mut self, symbols: Vec<String>) {
        let mut previous = std::mem::take(&mut self.ticker_receipts);
        self.ticker_receipts = symbols
            .into_iter()
            .map(|symbol| {
                let receipt = previous.remove(symbol.as_str()).flatten();
                (symbol.into_boxed_str(), receipt)
            })
            .collect();
    }

    // A delivery counts whether or not it changed anything; a kept or refreshed row is none.
    fn note_ticker_receipt(&mut self, index: u32, reported: u16) {
        if self.ticker_receipts.is_empty() {
            return;
        }
        let Some(ticker) = self.tickers.get(index as usize) else {
            return;
        };
        if let Some(receipt) = self.ticker_receipts.get_mut(ticker.symbol.as_str()) {
            *receipt = Some(receipt.unwrap_or(false) || reported & (1 << 2) != 0);
        }
    }

    // Bits 2, 3 and 4 of `TICKER_FIELDS` are last, mark and index.
    fn mark_references_seen(&mut self, index: u32, mask: u16) {
        if let Some(seen) = self.ticker_seen_at.get_mut(index as usize) {
            for (slot, bit) in [2, 3, 4].into_iter().enumerate() {
                if mask & (1 << bit) != 0 {
                    seen[slot] = self.clock;
                    self.ticker_untold[index as usize] |= 1 << slot;
                }
            }
        }
    }

    // High mask bits track observation changes independently of value deltas.
    fn set_observation_times(&mut self, index: u32, times: [f64; 3]) {
        if let Some(seen) = self.ticker_observed_at.get_mut(index as usize) {
            let mut mask = 0;
            for slot in 0..3 {
                if seen[slot].to_bits() != times[slot].to_bits() {
                    seen[slot] = times[slot];
                    mask |= 1 << (12 + slot);
                }
            }
            if mask != 0 && self.export_ticker_observations {
                let dirty = &mut self.ticker_masks[index as usize];
                if *dirty == 0 {
                    self.dirty_tickers.push(index);
                }
                *dirty |= mask;
            }
        }
    }

    // Bits 2, 3 and 4 of `TICKER_FIELDS` are last, mark and index.
    fn mark_observations_seen(&mut self, index: u32, mask: u16) {
        if let Some(mut times) = self.ticker_observed_at.get(index as usize).copied() {
            for (slot, bit) in [2, 3, 4].into_iter().enumerate() {
                if mask & (1 << bit) != 0 {
                    times[slot] = self.clock;
                }
            }
            self.set_observation_times(index, times);
        }
    }

    pub(crate) fn apply_shared_ticker(&mut self, ticker: &crate::public_feed::PublicTicker) {
        let before = self
            .ticker_index(&ticker.symbol)
            .and_then(|index| self.ticker_observed_at.get(index as usize))
            .copied();
        // Every row is written again on each feed update, whatever it brought.
        self.carry_ticker(&ticker.symbol, |target| ticker.apply(target));
        if let (Some(source), Some(index)) = (ticker.observed_at, self.ticker_index(&ticker.symbol))
        {
            let mut times = before.unwrap_or([f64::NEG_INFINITY; 3]);
            for (slot, value) in [ticker.last, ticker.mark, ticker.index]
                .into_iter()
                .enumerate()
            {
                if value.is_some() {
                    times[slot] = source[slot].unwrap_or(f64::NEG_INFINITY);
                }
            }
            self.set_observation_times(index, times);
        }
    }

    pub(crate) fn import_observation_times(&mut self, index: u32, times: [f64; 3]) {
        self.set_observation_times(index, times);
    }

    pub(crate) fn ticker_revision(&self) -> u64 {
        self.ticker_revision
    }

    fn ticker_index(&self, symbol: &str) -> Option<u32> {
        self.ticker_by_symbol.get(symbol).copied()
    }

    /// Recover a catalogue ticker omitted by a malformed seed when live data arrives.
    /// This does not claim that the REST ticker seed succeeded.
    pub fn ensure_ticker(&mut self, symbol: &str) -> Option<u32> {
        if let Some(index) = self.ticker_index(symbol) {
            return Some(index);
        }
        let market = self.market(symbol)?;
        let ticker = Ticker {
            id: market.id.clone(),
            symbol: market.symbol.clone(),
            ..Ticker::default()
        };
        let index = self.tickers.len() as u32;
        self.tickers.push(ticker);
        self.ticker_masks.push(0);
        self.ticker_row_revisions.push(self.ticker_revision);
        self.ticker_seen_at.push([f64::NEG_INFINITY; 3]);
        #[cfg(not(target_arch = "wasm32"))]
        self.ticker_quotes.push(Quoted::default());
        self.ticker_untold.push(0);
        self.ticker_observed_at.push([f64::NEG_INFINITY; 3]);
        self.ticker_by_symbol.insert(symbol.into(), index);
        self.changes.tickers_replaced = true;
        Some(index)
    }

    #[cfg(feature = "option-ticker-stream")]
    pub fn option_ticker(&self, symbol: &str) -> Option<&crate::option_chains::TickerOption> {
        self.option_tickers.get(&self.ticker_index(symbol)?)
    }

    #[cfg(feature = "option-ticker-stream")]
    pub fn set_option_ticker(&mut self, row: u32, quote: crate::option_chains::TickerOption) {
        let Some(mask) = self.ticker_masks.get_mut(row as usize) else {
            return;
        };
        if self.option_tickers.get(&row) == Some(&quote) {
            return;
        }
        self.option_tickers.insert(row, quote);
        if *mask == 0 {
            self.dirty_tickers.push(row);
        }
        *mask |= OPTION_TICKER_DIRTY;
    }

    /// Let live data add tickers for markets on this base after the seed, so a
    /// funded asset the seed omitted can still be valued.
    pub fn want_ticker_for_base(&mut self, base: &str) {
        if !self.wanted_ticker_bases.contains(base) {
            self.wanted_ticker_bases.insert(base.to_owned());
        }
    }

    /// Mutate ticker values, keeping its symbol identity; changed fields go out as deltas.
    /// `update` writes only what the exchange has just reported: a bid, ask or last it writes
    /// unchanged counts as reported now ([`Self::quoted_at`]). It may run again on a scratch row.
    pub fn update_ticker(&mut self, symbol: &str, update: impl FnMut(&mut Ticker)) {
        if let Some(index) = self.live_ticker_index(symbol) {
            self.update_ticker_at(index, update);
        }
    }

    /// [`Self::update_ticker`] with values that may be older than this call, such as a row that
    /// keeps earlier live prices: only what changes counts as reported now.
    pub fn carry_ticker(&mut self, symbol: &str, update: impl FnOnce(&mut Ticker)) {
        if let Some(index) = self.live_ticker_index(symbol) {
            self.write_ticker(index, 0, update);
        }
    }

    /// The row a live price of `symbol` goes to, if it has or may still get one.
    fn live_ticker_index(&mut self, symbol: &str) -> Option<u32> {
        // An existing row is the hot path: live feeds update every tick.
        match self.ticker_index(symbol) {
            Some(index) => Some(index),
            None => {
                // Before the seed, live data may recover a catalogue row;
                // afterwards the seed decides which markets have tickers (as TS
                // does), except for a funded asset a venue still needs to value.
                let recover = !self.loaded.tickers
                    || (!self.wanted_ticker_bases.is_empty()
                        && self
                            .market(symbol)
                            .is_some_and(|market| self.wanted_ticker_bases.contains(&market.base)));
                recover.then(|| self.ensure_ticker(symbol)).flatten()
            }
        }
    }

    /// The host time rows are dated by, for ages against `reference_seen_at`.
    pub fn clock(&self) -> f64 {
        self.clock
    }

    /// Replace a row with a price just read, which counts as seen now even when unchanged.
    /// One order asked for it, so it is no `TICKER_RECEIPTS` delivery.
    pub fn read_ticker(&mut self, ticker: Ticker) {
        const REFERENCES: u16 = 0b11100;
        if let Some(index) = self.ticker_index(&ticker.symbol) {
            self.without_receipt(&ticker.symbol.clone(), |store| {
                store.update_ticker_at_observed(index, REFERENCES, |row| row.clone_from(&ticker));
            });
            // Asked for and answered now, whether or not it moved.
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.ticker_quotes[index as usize] = Quoted::default();
                self.mark_quoted(index, REFERENCES, true);
            }
        }
    }

    /// Replace a row with a price to show, not to trade on: unlike a live update it never
    /// counts as a fresh reference (`protective_amend::fresh_reference`).
    pub fn show_ticker(&mut self, ticker: Ticker) {
        let symbol = ticker.symbol.clone();
        self.without_receipt(&symbol, |store| {
            store.carry_ticker(&symbol, |row| *row = ticker);
        });
        if let Some(index) = self.ticker_index(&symbol) {
            self.ticker_seen_at[index as usize] = [f64::NEG_INFINITY; 3];
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.ticker_quotes[index as usize] = Quoted::default();
            }
            self.set_observation_times(index, [f64::NEG_INFINITY; 3]);
        }
    }

    /// Frame-fed: whether a host narrowed the data source's tickers.
    #[cfg(feature = "command-ticker-interest")]
    pub fn source_narrowed(&self) -> bool {
        self.source_streams.is_some()
    }

    /// Frame-fed: whether the data source streams `symbol`; `None` when it never said.
    #[cfg(feature = "command-ticker-interest")]
    pub fn source_streams(&self, symbol: &str) -> Option<bool> {
        self.source_streams
            .as_ref()
            .map(|streams| streams.contains(symbol))
    }

    /// Frame-fed: the source's streamed tickers. A row that leaves them is only to show.
    #[cfg(feature = "command-ticker-interest")]
    pub fn set_source_streams(&mut self, streams: Option<std::collections::BTreeSet<String>>) {
        let before = std::mem::replace(&mut self.source_streams, streams);
        for index in 0..self.tickers.len() {
            let symbol = &self.tickers[index].symbol;
            if before.as_ref().is_none_or(|before| before.contains(symbol)) {
                self.date_source_ticker(index);
            }
        }
    }

    /// A frame's row the source does not stream never counts as seen, as in `show_ticker`.
    #[cfg(feature = "command-ticker-interest")]
    pub(crate) fn date_source_ticker(&mut self, index: usize) {
        let row = self.tickers.get(index);
        if row.is_some_and(|row| self.source_streams(&row.symbol) == Some(false)) {
            self.ticker_seen_at[index] = [f64::NEG_INFINITY; 3];
            self.set_observation_times(index as u32, [f64::NEG_INFINITY; 3]);
        }
    }

    fn without_receipt(&mut self, symbol: &str, update: impl FnOnce(&mut Self)) {
        let before = self.ticker_receipts.get(symbol).copied();
        update(self);
        if let (Some(before), Some(slot)) = (before, self.ticker_receipts.get_mut(symbol)) {
            *slot = before;
        }
    }

    /// Mutate a row of the current ticker table; rebuild cached indexes on replacement.
    pub fn update_ticker_at(&mut self, index: u32, update: impl FnMut(&mut Ticker)) {
        self.update_ticker_at_observed(index, 0, update);
    }

    /// Update a current ticker row and record the fields a venue actually observed,
    /// including unchanged values. Cached indexes must be rebuilt on replacement.
    pub fn update_ticker_at_observed(
        &mut self,
        index: u32,
        observed: u16,
        mut update: impl FnMut(&mut Ticker),
    ) {
        self.write_ticker(index, observed, &mut update);
        #[cfg(not(target_arch = "wasm32"))]
        self.note_repeated_quote(index, update);
    }

    /// An adapter need not say which prices a message repeated: run on a scratch row whose quote
    /// differs, `update` shows which ones it writes. One that shows none was not heard. The stored
    /// row is not touched, and nothing goes to the page. It runs only until the row is heard once
    /// after its connection ended, so not at all while none has. Only native hosts need it.
    #[cfg(not(target_arch = "wasm32"))]
    fn note_repeated_quote(&mut self, index: u32, mut update: impl FnMut(&mut Ticker)) {
        if !self.quote_unheard(index) {
            return;
        }
        let Some(row) = self.tickers.get(index as usize) else {
            return;
        };
        let other = |value: f64| if value.is_finite() { value + 1.0 } else { 1.0 };
        let mut scratch = row.clone();
        scratch.bid = other(row.bid);
        scratch.ask = other(row.ask);
        scratch.last = other(row.last);
        let quote = |row: &Ticker| [row.bid, row.ask, row.last].map(f64::to_bits);
        let before = quote(&scratch);
        #[cfg(any(test, feature = "test-support"))]
        {
            self.quote_passes += 1;
        }
        update(&mut scratch);
        let mut written = 0;
        for (bit, (before, after)) in before.iter().zip(quote(&scratch)).enumerate() {
            written |= u16::from(*before != after) << bit;
        }
        self.mark_quoted(index, written, true);
    }

    fn write_ticker(&mut self, index: u32, observed: u16, update: impl FnOnce(&mut Ticker)) {
        let Some(ticker) = self.tickers.get_mut(index as usize) else {
            return;
        };
        #[cfg(debug_assertions)]
        let symbol = ticker.symbol.clone();
        let before = ticker_values(ticker);
        update(ticker);
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            ticker.symbol, symbol,
            "ticker identity changes require set_tickers"
        );
        let after = ticker_values(ticker);
        let mut mask = 0u16;
        for (bit, (a, b)) in before.iter().zip(after.iter()).enumerate() {
            if a.to_bits() != b.to_bits() {
                mask |= 1 << bit;
            }
        }
        let reported = mask | observed;
        self.note_ticker_receipt(index, reported);
        if reported == 0 {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.mark_quoted(index, reported, mask == 0);
        self.mark_references_seen(index, reported);
        self.mark_observations_seen(index, reported);
        if mask == 0 {
            return;
        }
        self.ticker_revision = self.ticker_revision.wrapping_add(1);
        self.ticker_row_revisions[index as usize] = self.ticker_revision;
        let slot = &mut self.ticker_masks[index as usize];
        if *slot == 0 {
            self.dirty_tickers.push(index);
        }
        *slot |= mask;
    }

    pub fn orders(&self) -> &[Order] {
        &self.orders
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn filled_stop_groups(&self) -> Option<Arc<VecDeque<FilledStopGroup>>> {
        self.filled_stop_groups.clone()
    }

    /// Publish venue-validated stop closures to native algo hosts.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_filled_stop_groups(&mut self, groups: VecDeque<FilledStopGroup>) {
        if self.filled_stop_groups.as_deref() == Some(&groups)
            || (groups.is_empty() && self.filled_stop_groups.is_none())
        {
            return;
        }
        self.filled_stop_groups = (!groups.is_empty()).then(|| Arc::new(groups));
        self.changes.orders = true;
    }

    pub fn order(&self, id: &str) -> Option<&Order> {
        self.orders.iter().find(|order| order.id == id)
    }

    /// The one open row carrying this client ID. A venue need not keep client IDs
    /// unique, so two rows sharing it name neither.
    pub fn order_by_client_id(&self, client_id: &str) -> Option<&Order> {
        let mut rows = self
            .orders
            .iter()
            .filter(|order| order.client_order_id.as_deref() == Some(client_id));
        rows.next().filter(|_| rows.next().is_none())
    }

    /// Last open row: the latest 64 confirmed losses or pending reset candidates for at
    /// most a day, else an active UI cancel's pinned row. A later native row or explicit
    /// removal supersedes any copy.
    pub fn lost_order(&self, id: &str) -> Option<&Order> {
        if self.order(id).is_some() {
            return None;
        }
        self.reset_orders
            .iter()
            .rev()
            .chain(self.lost_orders.iter().rev())
            .find(|(at, order)| order.id == id && self.clock - at < LOST_ORDER_KEPT_MS)
            .map(|(_, order)| order)
            .or_else(|| {
                self.visible_cancel_orders
                    .values()
                    .find(|order| order.id == id)
            })
    }

    /// The open row of `id`, or the last one an out-of-date list dropped: enough to
    /// address its cancel.
    pub fn last_known_order(&self, id: &str) -> Option<&Order> {
        self.order(id).or_else(|| self.lost_order(id))
    }

    /// Pin a UI-only row until its cancel settles without evicting native lost copies.
    /// A snapshot may catch up after the bulk cancel planned: current native identity
    /// wins, but that row still needs the extra cancel.
    pub(crate) fn keep_visible_cancel_order(
        &mut self,
        command: crate::CommandId,
        order: &Order,
    ) -> bool {
        let open = |row: &Order| !matches!(row.status, OrderStatus::Closed | OrderStatus::Canceled);
        // A creating row's id is a placeholder, not the venue's order.
        if order.id.is_empty()
            || order.symbol.is_empty()
            || !open(order)
            || order.status == OrderStatus::Creating
        {
            return false;
        }
        if self
            .visible_cancel_orders
            .values()
            .any(|known| known.id == order.id)
        {
            return false;
        }
        let kept = self
            .order(&order.id)
            .or_else(|| self.lost_order(&order.id))
            .unwrap_or(order);
        if kept.symbol != order.symbol || !open(kept) {
            return false;
        }
        self.visible_cancel_orders.insert(command, kept.clone());
        true
    }

    /// The UI row `command` pinned: its id names the native order, not a client index.
    pub fn visible_cancel_order(&self, command: crate::CommandId) -> Option<&Order> {
        self.visible_cancel_orders.get(&command)
    }

    pub(crate) fn retain_visible_cancels(&mut self, commands: &[crate::CommandId]) {
        self.visible_cancel_orders
            .retain(|command, _| commands.contains(command));
    }

    /// Capacity eviction makes absence of a lost copy inconclusive for a day.
    pub fn lost_order_copies_evicted(&self) -> bool {
        self.lost_order_evicted_at
            .is_some_and(|at| self.clock - at < LOST_ORDER_KEPT_MS)
    }

    /// Every native kept copy [`Store::lost_order`] still answers, e.g. to find the
    /// dropped legs a native parent cancel also ends. UI cancel pins are not native
    /// evidence, so no parent cancel claims them; their own command settles them.
    pub fn lost_orders(&self) -> impl Iterator<Item = &Order> {
        self.lost_orders
            .iter()
            .chain(self.reset_orders.iter())
            .filter(|(at, order)| {
                self.clock - at < LOST_ORDER_KEPT_MS && self.order(&order.id).is_none()
            })
            .map(|(_, order)| order)
    }

    /// A venue reported these orders finished: their kept copies, if any, end.
    pub fn forget_lost_orders(&mut self, ids: &[&str]) {
        self.visible_cancel_orders
            .retain(|_, order| !ids.contains(&order.id.as_str()));
        self.reset_orders
            .retain(|(_, order)| !ids.contains(&order.id.as_str()));
        if !self.lost_orders.is_empty() {
            self.lost_orders
                .retain(|(_, order)| !ids.contains(&order.id.as_str()));
        }
    }

    /// Remembers the open rows of `before` the list no longer has.
    /// The number of the next note of `note_filled`.
    #[cfg(feature = "cancel-split")]
    pub(crate) fn filled_mark(&self) -> u64 {
        self.filled_notes
    }

    /// Order `id` had filled by `filled` at least when its row went, or a fill named it.
    pub(crate) fn note_filled(&mut self, id: &str, filled: f64) {
        const KEPT: usize = 256;
        if self.filled_orders.len() == KEPT {
            self.filled_orders.pop_front();
        }
        (self.filled_orders).push_back((self.filled_notes, id.to_owned(), filled));
        self.filled_notes += 1;
    }

    /// Whether order `id` is known to have filled by more than `beyond` in a note since `mark`.
    #[cfg(feature = "cancel-split")]
    pub(crate) fn filled_since(&self, mark: u64, id: &str, beyond: f64) -> bool {
        (self.filled_orders.iter())
            .any(|(at, own, filled)| *at >= mark && own == id && *filled > beyond)
    }

    fn note_ended_fill(&mut self, order: &Order) {
        if order.status == OrderStatus::Closed {
            self.note_filled(&order.id, f64::INFINITY);
        } else if order.filled > 0.0 {
            self.note_filled(&order.id, order.filled);
        }
    }

    fn note_lost(&mut self, before: impl Iterator<Item = (f64, Order)>) {
        let clock = self.clock;
        let before: Vec<(f64, Order)> = before.collect();
        for (_, order) in &before {
            if self.order(&order.id).is_none() {
                self.note_ended_fill(order);
            }
        }
        let orders = &self.orders;
        let listed = |id: &str| orders.iter().any(|order| order.id == id);
        // A listed native row supersedes a UI pin for good, terminal or not.
        self.visible_cancel_orders
            .retain(|_, order| !listed(&order.id));
        self.lost_orders
            .retain(|(at, order)| clock - at < LOST_ORDER_KEPT_MS && !listed(&order.id));
        self.reset_orders
            .retain(|(at, order)| clock - at < LOST_ORDER_KEPT_MS && !listed(&order.id));
        for (at, order) in before {
            // Any row of it is newer evidence than a copy kept earlier.
            self.lost_orders.retain(|(_, kept)| kept.id != order.id);
            let open = !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled);
            if open && !listed(&order.id) && clock - at < LOST_ORDER_KEPT_MS {
                if self.lost_orders.len() == LOST_ORDERS_KEPT {
                    self.lost_orders.pop_front();
                    self.lost_order_evicted_at = Some(clock);
                }
                self.lost_orders.push_back((at, order));
            }
        }
    }

    /// Late-ACK reconciliation, and a native host's cheap "did any order row
    /// change" check; logical reads use `begin_orders_snapshot`.
    pub fn orders_revision(&self) -> u64 {
        self.orders_revision
    }

    /// A view confirmed under one generation says nothing after a gap opened since (TEAL-935).
    pub fn orders_freshness(&self) -> u64 {
        self.orders_freshness
    }

    /// Capture once before issuing a logical order read. Exhaustion is permanent.
    pub fn begin_orders_snapshot(&mut self) -> Option<OrderSnapshotToken> {
        #[cfg(feature = "repair-mutations")]
        {
            let stamp = self.order_snapshot_epoch.stamp()?;
            self.snapshot_begins += 1;
            Some(OrderSnapshotToken(stamp, self.snapshot_begins))
        }
        #[cfg(not(feature = "repair-mutations"))]
        self.order_snapshot_epoch.stamp().map(OrderSnapshotToken)
    }

    /// How many order snapshots have begun; a later token's begin is larger.
    #[cfg(feature = "repair-mutations")]
    pub(crate) fn snapshot_begins(&self) -> u64 {
        self.snapshot_begins
    }

    /// Read-only checks do not consume authority (for page joins and auth evidence).
    pub fn orders_snapshot_current(&self, token: &OrderSnapshotToken) -> bool {
        self.order_snapshot_epoch.current(&token.0)
    }

    /// Accepted native writes, including absent-row ACKs, invalidate older reads.
    /// Call explicitly at the venue's write boundaries; WS row admission and
    /// sibling snapshot publication need not advance this selective fence.
    pub fn invalidate_order_snapshots(&mut self) {
        self.order_snapshot_epoch.advance();
    }

    /// Validate all authority before native-cache application AND row publication.
    /// The callback receives current rows read-only and returns owned final rows.
    /// It must be infallible and synchronous: no I/O, command callbacks
    /// or reborrowing this Store. This is not a panic-recovery transaction.
    pub fn commit_orders_snapshot<I, F>(&mut self, tokens: I, publish: F) -> bool
    where
        I: IntoIterator<Item = OrderSnapshotToken>,
        F: FnOnce(&[Order]) -> Vec<Order>,
    {
        self.commit_orders_snapshot_part(tokens, None, publish)
    }

    /// `commit_orders_snapshot` for a read of one part of the account (see `set_orders_part`).
    pub fn commit_orders_snapshot_part<I, F>(
        &mut self,
        tokens: I,
        part: Option<(&str, &[&str])>,
        publish: F,
    ) -> bool
    where
        I: IntoIterator<Item = OrderSnapshotToken>,
        F: FnOnce(&[Order]) -> Vec<Order>,
    {
        let mut any = false;
        for token in tokens {
            any = true;
            if !self.orders_snapshot_current(&token) {
                return false;
            }
        }
        if !any {
            return false;
        }
        let orders = publish(&self.orders);
        match part {
            Some(part) => self.set_orders_part(orders, Some(part)),
            None => self.set_orders(orders),
        }
        true
    }

    /// Earliest request release time covered by the last complete account order read.
    pub fn account_read_cover(&self) -> Option<f64> {
        self.read_covers.account()
    }

    /// When the last account list whose rows are all the venue's own was asked for, at a venue that
    /// commits no read cover (Coinbase). Host-only, so it grants a client no authority.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn account_orders_listed_at(&self) -> Option<f64> {
        self.orders_listed_at
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_account_orders_listed_at(&mut self, asked: f64) {
        self.orders_listed_at = Some(asked);
        self.changes.orders = true;
    }

    /// The causal covers the rows hold now, as `ORDERS_READ_TOKEN` carries them to a page: each
    /// token of a `RefreshOrdersWithToken` a later read answered, until a row change withdraws it.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn orders_read_covers(&self) -> Vec<crate::model::OrdersReadCover> {
        self.read_covers
            .causal_covers(self.clock)
            .map(|(token, account, symbols)| {
                let mut symbols: Vec<String> = symbols.map(str::to_owned).collect();
                symbols.sort_unstable();
                crate::model::OrdersReadCover {
                    token: token.to_owned(),
                    symbols: (!account).then_some(symbols),
                }
            })
            .collect()
    }

    /// Every required order read has answered: orders are loaded, rows as they are. Startup may
    /// end on a failed read, so this never says that a stream gap has been read over.
    pub fn set_orders_loaded(&mut self) {
        self.set_loaded(|loaded| loaded.orders = true);
    }

    /// The private stream has a gap: a loaded order list may miss changes until every part of
    /// the account has been listed again.
    pub(crate) fn mark_orders_stale(&mut self, now: f64) {
        self.orders_gap = (now, Vec::new());
        self.orders_freshness = self.orders_freshness.wrapping_add(1);
        self.set_loaded(|loaded| loaded.orders_stale = loaded.orders);
        self.set_orders_stale_symbols(Vec::new());
    }

    /// `symbol` has a working order the SDK can't read, so its rows prove nothing. A list already
    /// stale for the account stays so, and `symbol` must name a market.
    pub(crate) fn mark_orders_stale_on(&mut self, symbol: &str) {
        if !self.loaded.orders || self.orders_stale_everywhere() || self.orders_stale_for(symbol) {
            return;
        }
        self.orders_freshness = self.orders_freshness.wrapping_add(1);
        self.set_loaded(|loaded| loaded.orders_stale = true);
        let mut symbols = std::mem::take(&mut self.orders_stale_symbols);
        symbols.push(symbol.into());
        self.set_orders_stale_symbols(symbols);
    }

    /// The account was listed whole by a read sent at `sent`, but for orders on `symbols` the SDK
    /// can't read. Nothing changes when the list went stale for the account after that.
    pub(crate) fn orders_listed_except(&mut self, sent: f64, symbols: &[String]) -> bool {
        if !self.loaded.orders || sent < self.orders_gap.0 || symbols.is_empty() {
            return false;
        }
        let mut symbols: Vec<Box<str>> = symbols.iter().map(|s| s.as_str().into()).collect();
        symbols.sort_unstable();
        symbols.dedup();
        if symbols.iter().any(|symbol| !self.orders_stale_for(symbol)) {
            self.orders_freshness = self.orders_freshness.wrapping_add(1);
        }
        self.set_loaded(|loaded| loaded.orders_stale = true);
        self.set_orders_stale_symbols(symbols);
        true
    }

    /// Drops the stale symbols `keep` refuses; the last one leaves the list as stale as it was.
    pub(crate) fn retain_orders_stale_symbols(&mut self, keep: impl Fn(&str) -> bool) {
        let kept: Vec<Box<str>> = self
            .orders_stale_symbols
            .iter()
            .filter(|symbol| keep(symbol))
            .cloned()
            .collect();
        if !kept.is_empty() {
            self.set_orders_stale_symbols(kept);
        }
    }

    pub(crate) fn set_orders_stale_symbols(&mut self, symbols: Vec<Box<str>>) {
        if self.orders_stale_symbols != symbols {
            self.orders_stale_symbols = symbols;
            self.changes.status = true;
        }
    }

    /// The symbols the list is stale for, when it is current for every other one. Empty while
    /// `loaded.orders_stale` means the whole account is stale.
    pub fn orders_stale_symbols(&self) -> &[Box<str>] {
        if self.loaded.orders_stale {
            &self.orders_stale_symbols
        } else {
            &[]
        }
    }

    /// The list is stale for the whole account: a gap, a failed read, or an order on no known symbol.
    pub fn orders_stale_everywhere(&self) -> bool {
        self.loaded.orders_stale && self.orders_stale_symbols.is_empty()
    }

    /// Whether `symbol`'s rows may miss an order.
    pub fn orders_stale_for(&self, symbol: &str) -> bool {
        self.loaded.orders_stale
            && (self.orders_stale_symbols.is_empty()
                || self
                    .orders_stale_symbols
                    .iter()
                    .any(|stale| **stale == *symbol))
    }

    /// `part` of the account was listed whole since the gap; `account` names every part.
    fn orders_relisted(&mut self, part: &str, account: &[&str]) {
        if !self.loaded.orders_stale {
            return;
        }
        let listed = &mut self.orders_gap.1;
        if !listed.iter().any(|known| **known == *part) {
            listed.push(part.into());
        }
        if account
            .iter()
            .all(|part| listed.iter().any(|known| **known == **part))
        {
            self.set_loaded(|loaded| loaded.orders_stale = false);
        }
    }

    /// `set_orders` with rows that are not a whole new list: one `part` of the account (with
    /// the names of all its parts), or `None` for rows kept after a failed or discarded read.
    pub fn set_orders_part(&mut self, orders: Vec<Order>, part: Option<(&str, &[&str])>) {
        let stale = self.loaded.orders_stale;
        let symbols = std::mem::take(&mut self.orders_stale_symbols);
        self.set_orders(orders);
        if stale {
            self.set_loaded(|loaded| loaded.orders_stale = true);
            self.orders_stale_symbols = symbols;
            if let Some((part, account)) = part {
                self.orders_relisted(part, account);
            }
        }
    }

    /// The row sequence a read released now records (`OrderReadMark::seq`).
    pub fn order_read_sequence(&self) -> u64 {
        self.read_covers.sequence()
    }

    /// What `commit_orders_read` with these rows would refuse, decided now and
    /// changing nothing: `None` when it would refuse the whole read. A venue
    /// keeping its own per-order state applies it only for symbols this admits,
    /// then commits the same rows in the same handler.
    pub fn orders_read_refusals(
        &self,
        read: OrderReadMark,
        scope: OrderReadScope<'_>,
        in_scope: impl Fn(&str) -> bool,
        rows: &[Order],
    ) -> Option<Vec<String>> {
        let selects = |symbol: &str| match scope {
            OrderReadScope::Account { .. } => in_scope(symbol),
            OrderReadScope::Symbols(listed) => listed.contains(&symbol),
        };
        let (_, admission) = self.admit_orders_read(read, scope, &selects, rows);
        (!admission.whole_scope_refused).then_some(admission.refused)
    }

    /// The symbols a read speaks for, and which of them it may replace.
    fn admit_orders_read(
        &self,
        read: OrderReadMark,
        scope: OrderReadScope<'_>,
        selects: &dyn Fn(&str) -> bool,
        rows: &[Order],
    ) -> (Vec<String>, crate::order_read_cover::Admission) {
        let mut candidates: Vec<String> = Vec::new();
        let listed: &[&str] = match scope {
            OrderReadScope::Symbols(listed) => listed,
            OrderReadScope::Account { .. } => &[],
        };
        // A symbol changed after the release is a candidate even with no row
        // left: provenance outlives removal.
        for symbol in self
            .orders
            .iter()
            .chain(rows.iter())
            .map(|order| order.symbol.as_str())
            .chain(listed.iter().copied())
            .chain(self.read_covers.changed_after(read))
        {
            if selects(symbol) && !candidates.iter().any(|known| known == symbol) {
                candidates.push(symbol.to_owned());
            }
        }
        let admission = self
            .read_covers
            .admit(read, scope, candidates.iter().map(String::as_str));
        (candidates, admission)
    }

    #[cfg(feature = "order-locks")]
    pub(crate) fn set_orders_read_token(
        &mut self,
        epoch: u64,
        token: String,
        symbols: Option<&[String]>,
    ) -> bool {
        self.read_covers
            .set_token(epoch, token, symbols, self.clock)
    }

    #[cfg(feature = "order-locks")]
    pub(crate) fn orders_coverage_revision(&self, symbol: Option<&str>) -> u64 {
        symbol.map_or_else(
            || self.read_covers.last_mutation(),
            |symbol| self.read_covers.symbol_revision(symbol),
        )
    }

    /// Commit one read's rows for `scope`, atomically with the cover it proves.
    /// A symbol whose rows changed after the read was released keeps them, and
    /// the read proves nothing for it; an account scope committed after the
    /// read refuses all of it. `in_scope` selects an account scope's symbols.
    /// `unproven` names symbols whose rows the read could not map (rejected or
    /// unsupported rows); its rows still commit, but it proves no cover for
    /// them, and an empty symbol (a row naming no market) proves none at all.
    /// Returns the refused symbols, or `None` when the whole read was refused.
    pub fn commit_orders_read(
        &mut self,
        read: OrderReadMark,
        scope: OrderReadScope<'_>,
        in_scope: impl Fn(&str) -> bool,
        rows: Vec<Order>,
        unproven: &[String],
    ) -> Option<Vec<String>> {
        let selects = |symbol: &str| match scope {
            OrderReadScope::Account { .. } => in_scope(symbol),
            OrderReadScope::Symbols(listed) => listed.contains(&symbol),
        };
        let (candidates, admission) = self.admit_orders_read(read, scope, &selects, &rows);
        if admission.whole_scope_refused {
            return None;
        }
        let refused = admission.refused;
        let kept = |order: &Order| !selects(&order.symbol) || refused.contains(&order.symbol);
        let mut next: Vec<Order> = self
            .orders
            .iter()
            .filter(|order| kept(order))
            .cloned()
            .collect();
        next.extend(rows.into_iter().filter(|order| !kept(order)));
        keep_places(&mut next, |order| &order.id, self.order_places());
        let written: Vec<String> = candidates
            .into_iter()
            .filter(|symbol| !refused.contains(symbol))
            .collect();
        let complete = self.read_covers.committed(
            read,
            scope,
            &written,
            refused.is_empty() && unproven.is_empty(),
            unproven,
        );
        if next != self.orders {
            self.orders_revision = self.orders_revision.saturating_add(1);
            let before = std::mem::replace(&mut self.orders, next);
            let clock = self.clock;
            self.note_lost(before.into_iter().map(|order| (clock, order)));
            self.changes.orders = true;
        } else if self.read_covers.any() {
            // The cover moved: send it, beside the unchanged rows.
            self.changes.orders = true;
        }
        if complete {
            self.set_orders_loaded();
        }
        if let OrderReadScope::Account { key, account } = scope
            && read.sent >= self.orders_gap.0
            && refused.is_empty()
            && unproven.is_empty()
        {
            self.orders_relisted(key, account);
        }
        Some(refused)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn exhaust_order_snapshots_for_test(&mut self) {
        self.order_snapshot_epoch.exhaust_for_test();
    }

    /// Replace every order with a venue snapshot.
    /// Frame ingest: a data source's snapshot replaces every account section,
    /// so they start empty and unloaded (markets and tickers stay).
    pub fn reset_account(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.filled_stop_groups = None;
            self.orders_listed_at = None;
        }
        let before = std::mem::take(&mut self.orders);
        // Failed snapshots may leave candidates from an earlier reset. Bound
        // their combined list by the larger batch, never by the number of resets.
        let limit = self.reset_orders.len().max(before.len());
        let clock = self.clock;
        let replaced: HashSet<_> = before.iter().map(|order| order.id.as_str()).collect();
        self.reset_orders.retain(|(at, order)| {
            clock - at < LOST_ORDER_KEPT_MS && !replaced.contains(order.id.as_str())
        });
        self.lost_orders.retain(|(at, order)| {
            clock - at < LOST_ORDER_KEPT_MS && !replaced.contains(order.id.as_str())
        });
        for order in before {
            if !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                if self.reset_orders.len() == limit {
                    self.reset_orders.pop_front();
                    self.lost_order_evicted_at = Some(clock);
                }
                self.reset_orders.push_back((clock, order));
            }
        }
        self.orders_revision = self.orders_revision.saturating_add(1);
        self.orders_freshness = self.orders_freshness.wrapping_add(1);
        self.read_covers.reset();
        for position in std::mem::take(&mut self.positions) {
            if !self.reset_position_ids.contains(&position.id) {
                self.reset_position_ids.push(position.id);
            }
        }
        self.position_native_extras.clear();
        self.balance = Balance::default();
        self.coin_balances = None;
        self.currency_balances = None;
        self.settings.clear();
        self.hedged = false;
        self.loaded.balance = false;
        self.loaded.orders = false;
        self.loaded.orders_stale = false;
        self.orders_stale_symbols.clear();
        self.loaded.positions = false;
        self.loaded.positions_complete = false;
        self.positions_except.clear();
        self.loaded.positions_stale = false;
        self.positions_gap = None;
        self.currencies_gap = None;
        self.positions_asked.proven = None;
        self.changes.orders = true;
        self.changes.positions = true;
        self.changes.balance = true;
        self.changes.settings = true;
        self.changes.status = true;
    }

    /// The listed orders' ids in place order, led by those a reset cleared.
    fn order_places(&self) -> impl Iterator<Item = &str> {
        let cleared = self.reset_orders.iter().map(|(_, order)| order);
        cleared.chain(&self.orders).map(|order| order.id.as_str())
    }

    /// Replace the list. An order already listed keeps its place; new ones follow.
    pub fn set_orders(&mut self, mut orders: Vec<Order>) {
        keep_places(&mut orders, |order| &order.id, self.order_places());
        self.orders_revision = self.orders_revision.saturating_add(1);
        self.read_covers.mutated_all();
        let before = std::mem::replace(&mut self.orders, orders);
        let pending = std::mem::take(&mut self.reset_orders);
        let clock = self.clock;
        self.note_lost(
            pending
                .into_iter()
                .chain(before.into_iter().map(|order| (clock, order))),
        );
        self.changes.orders = true;
        self.set_loaded(|loaded| {
            loaded.orders = true;
            loaded.orders_stale = false;
        });
    }

    /// Insert or replace by id. A closed or canceled row stays, with its
    /// status, until the next snapshot replaces the list.
    pub fn upsert_order(&mut self, order: Order) {
        self.forget_lost_orders(&[order.id.as_str()]);
        self.orders_revision = self.orders_revision.saturating_add(1);
        self.read_covers.mutated(&order.symbol);
        match self
            .orders
            .iter()
            .position(|existing| existing.id == order.id)
        {
            Some(index) => {
                if self.orders[index].symbol != order.symbol {
                    self.read_covers.mutated(&self.orders[index].symbol);
                }
                self.orders[index] = order;
            }
            None => self.orders.push(order),
        }
        self.changes.orders = true;
    }

    /// Mutate one order in place; returns whether it exists.
    pub fn update_order(&mut self, id: &str, update: impl FnOnce(&mut Order)) -> bool {
        let Some(index) = self.orders.iter().position(|order| order.id == id) else {
            // News of a lost order (its fill, a trigger, its end) forgets its copy, but for
            // the engine's own Canceling mark, kept for a retry, and a partial fill, whose
            // remainder still rests and stays cancellable with its new size. A size-0
            // whole-position stop stays open unfilled (an Unknown or refused cancel's restore).
            if let Some((_, kept)) = self
                .reset_orders
                .iter_mut()
                .chain(self.lost_orders.iter_mut())
                .find(|(_, order)| order.id == id)
            {
                let mut marked = kept.clone();
                update(&mut marked);
                let unfilled_position_stop = marked.amount == 0.0 && marked.filled == 0.0;
                match marked.status {
                    OrderStatus::Canceling => {}
                    OrderStatus::Open
                        if marked.filled < marked.amount || unfilled_position_stop =>
                    {
                        *kept = marked;
                    }
                    _ => {
                        self.forget_lost_orders(&[id]);
                    }
                }
            }
            return false;
        };
        self.forget_lost_orders(&[id]);
        let order = &mut self.orders[index];
        self.orders_revision = self.orders_revision.saturating_add(1);
        let before = order.symbol.clone();
        update(order);
        let after = (order.symbol != before).then(|| order.symbol.clone());
        self.read_covers.mutated(&before);
        if let Some(after) = after {
            self.read_covers.mutated(&after);
        }
        self.changes.orders = true;
        true
    }

    pub fn set_order_status(&mut self, id: &str, status: OrderStatus) -> bool {
        self.update_order(id, |order| order.status = status)
    }

    pub fn remove_orders(&mut self, ids: &[&str]) {
        self.forget_lost_orders(ids);
        let removed: Vec<Order> = (self.orders.iter())
            .filter(|order| ids.contains(&order.id.as_str()))
            .filter(|order| order.filled > 0.0 || order.status == OrderStatus::Closed)
            .cloned()
            .collect();
        removed.iter().for_each(|order| self.note_ended_fill(order));
        let before = self.orders.len();
        let covers = &mut self.read_covers;
        self.orders.retain(|order| {
            let removed = ids.contains(&order.id.as_str());
            if removed {
                covers.mutated(&order.symbol);
            }
            !removed
        });
        if self.orders.len() != before {
            self.orders_revision = self.orders_revision.saturating_add(1);
            self.changes.orders = true;
        }
    }

    pub(crate) fn set_public_message_stats(
        &mut self,
        stats: crate::public_feed::PublicMessageStats,
        now: f64,
    ) {
        let current = self.public_message_stats.get_or_insert_default();
        if stats.replace {
            current.clear();
        }
        for row in stats.rows {
            current.insert(
                (row.group, row.topic),
                (row.subscribed, row.active, row.age_ms.map(|age| now - age)),
            );
        }
        self.changes.status = true;
    }

    pub fn positions(&self) -> &[Position] {
        &self.positions
    }

    /// When the last read that proved the positions complete was asked for, on the engine's clock, or earlier:
    /// what a list says holds only from then. None while no read has proved them since the account was reset.
    pub fn positions_requested_at(&self) -> Option<f64> {
        self.positions_asked.proven
    }

    /// How many lists proved the positions complete with no request to date them by, as a stream's do.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn positions_undated(&self) -> u64 {
        self.positions_asked.undated
    }

    /// The response being handled answers a request sent at `sent`; None once it is handled.
    pub(crate) fn note_read_landing(&mut self, sent: Option<f64>) {
        self.positions_asked.landed(sent);
    }

    /// Absence is meaningful only after a clean account-wide reconciliation.
    pub fn positions_complete(&self) -> bool {
        self.loaded.positions && self.loaded.positions_complete
    }

    /// The symbols, or market ids, of the only positions a list that is otherwise whole
    /// could not show: each on a market the SDK does not list. Empty while the list is complete,
    /// and while it is incomplete in any other way (TEAL-1258).
    pub fn positions_complete_except(&self) -> &[Box<str>] {
        if self.loaded.positions && !self.loaded.positions_complete {
            &self.positions_except
        } else {
            &[]
        }
    }

    /// Whether `symbol` with no row holds no position. `loaded.positions_stale` still says
    /// whether the list is current; a symbol the SDK does not list needs the whole list.
    pub fn positions_complete_for(&self, symbol: &str) -> bool {
        let (complete, except) = (self.positions_complete(), self.positions_complete_except());
        positions_cover(complete, except, self.market(symbol))
    }

    /// Whether the list proves nothing and a market was listed since it was asked for, so a new
    /// list can say more. A venue that does not poll its positions must then ask for one.
    pub fn positions_outlisted(&self) -> bool {
        self.markets_listed.is_some()
            && self.loaded.positions
            && !self.loaded.positions_complete
            && self.positions_except.is_empty()
    }

    /// A rejected/dropped row invalidates absence until a clean account census.
    pub fn invalidate_positions(&mut self) {
        self.set_positions_except(Vec::new());
        if self.loaded.positions_complete {
            self.loaded.positions_complete = false;
            self.changes.status = true;
        }
    }

    /// The private stream has a gap: the position list may miss changes until the whole account
    /// has been listed again.
    pub(crate) fn mark_positions_stale(&mut self, now: f64) {
        if self.no_positions {
            return;
        }
        self.positions_gap = Some(PositionsGap::new(now));
        self.set_loaded(|loaded| loaded.positions_stale = loaded.positions);
    }

    /// The private stream has a gap: the currency balances may miss changes until read again.
    pub(crate) fn mark_currency_balances_stale(&mut self, now: f64) {
        self.currencies_gap = Some(now);
    }

    /// The stream is only delivering again from now: a gap still open lasts until then.
    pub(crate) fn renew_currency_balances_gap(&mut self, now: f64) {
        if self.currencies_gap.is_some() {
            self.currencies_gap = Some(now);
        }
    }

    /// The response being handled listed every currency the account holds, with no row it could
    /// not read. Only one asked for after the gap ends it; a revaluation never does.
    pub fn currency_balances_read(&mut self) {
        let sent = self.positions_asked.landing;
        if self
            .currencies_gap
            .is_some_and(|gap| sent.is_some_and(|sent| sent >= gap))
        {
            self.currencies_gap = None;
        }
    }

    /// A streamed frame listed every currency the account holds. The stream delivers only once
    /// reopened, so the frame is newer than the gap.
    pub fn currency_balances_streamed(&mut self) {
        self.currencies_gap = None;
    }

    /// Whether `currency_balances` holds what the account holds now: loaded, and read whole since
    /// the private stream's last gap. A venue that never reports such a read stays out of date.
    pub fn currency_balances_current(&self) -> bool {
        self.loaded.balance && self.currencies_gap.is_none()
    }

    /// A private spot account holds no positions: its empty table is complete, and no gap makes it
    /// stale.
    pub fn set_no_positions(&mut self) {
        self.no_positions = true;
        self.positions_gap = None;
        self.set_positions(Vec::new());
        self.reconcile_positions(true);
        self.set_loaded(|loaded| loaded.positions_stale = false);
    }

    /// Call only after reconciling every account scope without rejected rows.
    /// Incremental updates and retained/recovery tables cannot establish this.
    pub fn reconcile_positions(&mut self, complete: bool) {
        self.reconcile_positions_except(complete, &[]);
    }

    /// `reconcile_positions` for a list whose every row was read but for those in `missing`, by
    /// the symbol or id their market would be listed under. One naming no symbol (""), or a
    /// listed market, leaves the list plainly incomplete, and so does any name while a market
    /// was listed after the read behind it was sent.
    pub fn reconcile_positions_except(&mut self, read: bool, missing: &[String]) {
        self.reconcile_positions_part(read, missing, "", &[""]);
    }

    /// `reconcile_positions_except` for a list read in parts: the whole of `part` landed now,
    /// `account` names every part, `read` is true while each one's last list was, however old,
    /// and `missing` holds what each of those could not show.
    pub fn reconcile_positions_part(
        &mut self,
        read: bool,
        missing: &[String],
        part: &str,
        account: &[&str],
    ) {
        let asked = self.positions_asked.listed(part);
        let outlisted = self
            .markets_listed
            .as_mut()
            .is_some_and(|listing| listing.outlives(part, asked, account));
        if !outlisted {
            self.markets_listed = None;
        }
        let named = read
            && (missing.is_empty() || !outlisted)
            && self.loaded.positions
            && self.positions.iter().all(|p| {
                p.contracts.is_finite()
                    && p.notional.is_finite()
                    && (p.contracts != 0.0 || p.notional == 0.0)
            })
            && missing.len() <= MAX_POSITIONS_EXCEPT
            && missing
                .iter()
                .all(|name| !name.is_empty() && !self.lists_market(name));
        let complete = named && missing.is_empty();
        let mut except: Vec<Box<str>> = Vec::new();
        if named {
            except.extend(missing.iter().map(|name| name.as_str().into()));
            except.sort_unstable();
            except.dedup();
        }
        self.set_positions_except(except);
        if self.loaded.positions_complete != complete {
            self.loaded.positions_complete = complete;
            self.changes.status = true;
        }
        if let Some(gap) = &mut self.positions_gap {
            let stale = gap.outlives(part, asked, account);
            self.set_loaded(|loaded| loaded.positions_stale = loaded.positions && stale);
        }
        if named {
            self.positions_asked.proved();
        }
    }

    fn lists_market(&self, name: &str) -> bool {
        self.market(name).is_some() || self.market_by_id(name).is_some()
    }

    /// From a list, or from the frame of a source that read one.
    pub(crate) fn set_positions_except(&mut self, names: Vec<Box<str>>) {
        if self.positions_except != names {
            self.positions_except = names;
            self.changes.status = true;
        }
    }

    /// Replace the list. A position already listed keeps its place, whatever order
    /// the caller built the list in; new ones follow (TEAL-1263).
    pub fn set_positions(&mut self, positions: Vec<Position>) {
        self.replace_positions(
            positions
                .into_iter()
                .map(|position| (position, PositionNativeExtras::default()))
                .collect(),
        );
    }

    fn replace_positions(&mut self, mut rows: Vec<(Position, PositionNativeExtras)>) {
        self.invalidate_positions();
        let cleared = std::mem::take(&mut self.reset_position_ids);
        let listed = self.positions.iter().map(|position| &position.id);
        keep_places(
            &mut rows,
            |(position, _)| &position.id,
            cleared.iter().chain(listed).map(String::as_str),
        );
        (self.positions, self.position_native_extras) = rows.into_iter().unzip();
        #[cfg(any(test, feature = "product-semantics"))]
        self.prune_position_greeks();
        #[cfg(feature = "prediction")]
        self.prune_prediction_holdings();
        self.changes.positions = true;
        let gap = self.positions_gap.is_some();
        self.set_loaded(|loaded| {
            loaded.positions_stale |= gap && !loaded.positions;
            loaded.positions = true;
        });
    }

    /// Keep the producer's native values and presence bits instead of deriving
    /// them again from the receiving store's possibly missing/stale catalogue.
    pub(crate) fn set_frame_positions(
        &mut self,
        positions: Vec<Position>,
        native_extras: Vec<[Option<f64>; 2]>,
    ) {
        assert_eq!(positions.len(), native_extras.len());
        let missing: Vec<String> = self
            .positions_complete_except()
            .iter()
            .map(|name| name.to_string())
            .collect();
        let read = self.positions_complete() || !missing.is_empty();
        let native_extras = native_extras
            .into_iter()
            .map(|values| PositionNativeExtras {
                values,
                imported: [true; 2],
            });
        self.replace_positions(positions.into_iter().zip(native_extras).collect());
        self.reconcile_positions_except(read, &missing);
    }

    #[cfg(feature = "prediction")]
    fn prune_prediction_holdings(&mut self) {
        if let Some(holdings) = &mut self.prediction_holdings {
            holdings.retain(|holding| {
                self.markets
                    .get(holding.market as usize)
                    .is_some_and(|market| {
                        self.positions
                            .iter()
                            .any(|position| position.symbol == market.symbol)
                    })
            });
        }
    }

    pub fn position(&self, id: &str) -> Option<&Position> {
        self.positions.iter().find(|p| p.id == id)
    }

    /// Insert or replace by id; only zero contracts AND zero notional close it.
    pub fn upsert_position(&mut self, position: Position) {
        let index = self.positions.iter().position(|p| p.id == position.id);
        if !position.contracts.is_finite()
            || !position.notional.is_finite()
            || (position.contracts == 0.0 && position.notional != 0.0)
        {
            self.invalidate_positions();
        }
        match (index, position.contracts == 0.0 && position.notional == 0.0) {
            (Some(index), true) => {
                self.positions.remove(index);
                self.position_native_extras.remove(index);
            }
            (Some(index), false) => {
                self.position_native_extras[index].update(&mut self.positions[index], |stored| {
                    *stored = position;
                });
            }
            (None, true) => return,
            (None, false) => {
                self.positions.push(position);
                self.position_native_extras
                    .push(PositionNativeExtras::default());
            }
        }
        #[cfg(any(test, feature = "product-semantics"))]
        self.prune_position_greeks();
        #[cfg(feature = "prediction")]
        self.prune_prediction_holdings();
        self.changes.positions = true;
    }

    /// Change positions in place; only proven zero-exposure rows are removed.
    pub fn update_positions(&mut self, mut update: impl FnMut(&mut Position)) {
        for (position, native) in self
            .positions
            .iter_mut()
            .zip(&mut self.position_native_extras)
        {
            native.update(position, &mut update);
        }
        // Filter the sidecar using the same rows before compacting positions.
        let mut rows = self.positions.iter();
        self.position_native_extras.retain(|_| {
            rows.next()
                .is_some_and(|p| p.contracts != 0.0 || p.notional != 0.0)
        });
        self.positions
            .retain(|p| p.contracts != 0.0 || p.notional != 0.0);
        if self.positions.iter().any(|p| {
            !p.contracts.is_finite()
                || !p.notional.is_finite()
                || (p.contracts == 0.0 && p.notional != 0.0)
        }) {
            self.invalidate_positions();
        }
        #[cfg(any(test, feature = "product-semantics"))]
        self.prune_position_greeks();
        #[cfg(feature = "prediction")]
        self.prune_prediction_holdings();
        self.changes.positions = true;
    }

    pub fn balance(&self) -> &Balance {
        &self.balance
    }

    /// `None` means this venue has never supplied collateral holdings. An empty
    /// slice explicitly clears previously supplied holdings in the consumer.
    pub fn coin_balances(&self) -> Option<&[CoinBalance]> {
        self.coin_balances.as_deref()
    }

    pub fn set_coin_balances(&mut self, coins: Vec<CoinBalance>) {
        if self.coin_balances.as_ref() != Some(&coins) {
            self.coin_balances = Some(coins);
            self.changes.balance = true;
        }
    }

    /// Back to never supplied: a frame-fed source that no longer reports collateral.
    pub fn clear_coin_balances(&mut self) {
        if self.coin_balances.take().is_some() {
            self.changes.balance = true;
        }
    }

    /// `None` means unspecified; an explicitly empty slice clears the consumer.
    pub fn currency_balances(&self) -> Option<&[CurrencyBalance]> {
        self.currency_balances.as_deref()
    }

    pub fn set_currency_balances(&mut self, currencies: Vec<CurrencyBalance>) {
        if self.currency_balances.as_ref() != Some(&currencies) {
            self.currency_balances = Some(currencies);
            self.changes.balance = true;
        }
    }

    /// Final physical HTTP outcomes, shared by hosted and LOCAL engines.
    pub fn record_request_outcome(&mut self, status: Option<u16>) {
        let index = match status {
            Some(200..=299) => 0,
            Some(418 | 429) => 1,
            Some(401 | 403) => 2,
            None => 3,
            _ => 4,
        };
        self.request_stats[index] = self.request_stats[index].saturating_add(1);
        self.changes.status = true;
    }

    /// Opaque venue metadata is decoded only at the host boundary.
    pub fn balance_info_json(&self) -> Option<&str> {
        self.balance_info_json.as_deref()
    }
    pub fn set_balance_info_json(&mut self, info: String) {
        if self.balance_info_json.as_ref() != Some(&info) {
            self.balance_info_json = Some(info);
            self.changes.balance = true;
        }
    }

    pub fn set_balance(&mut self, balance: Balance) {
        if !self.loaded.balance || balance != self.balance {
            self.balance = balance;
            self.changes.balance = true;
        }
        self.set_loaded(|loaded| loaded.balance = true);
    }

    pub fn setting(&self, symbol: &str) -> Option<MarketSetting> {
        self.settings.get(symbol).copied()
    }

    /// Replace every market's settings.
    pub fn set_settings(&mut self, settings: impl IntoIterator<Item = (u32, MarketSetting)>) {
        self.settings = settings
            .into_iter()
            .filter_map(|(index, setting)| {
                self.markets
                    .get(index as usize)
                    .map(|market| (market.symbol.clone().into_boxed_str(), setting))
            })
            .collect();
        self.sync_position_leverages();
        self.changes.settings = true;
        #[cfg(feature = "metadata-freshness")]
        if let Some(metadata) = &mut self.metadata {
            metadata.changed(None);
        }
    }

    /// Replace every market's settings, keyed by symbol.
    pub fn replace_settings<'a>(
        &mut self,
        settings: impl IntoIterator<Item = (&'a str, MarketSetting)>,
    ) {
        let settings: HashMap<Box<str>, MarketSetting> = settings
            .into_iter()
            .map(|(symbol, setting)| (symbol.into(), setting))
            .collect();
        if settings != self.settings {
            self.settings = settings;
            self.sync_position_leverages();
            self.changes.settings = true;
            #[cfg(feature = "metadata-freshness")]
            if let Some(metadata) = &mut self.metadata {
                metadata.changed(None);
            }
        }
    }

    fn sync_position_leverages(&mut self) {
        for position in &mut self.positions {
            // Venue-reported leverage is authoritative. Settings may fill an
            // unknown row, but an ACK cannot confirm a new position leverage.
            if position.leverage.is_finite() && position.leverage > 0.0 {
                continue;
            }
            let Some(setting) = self.settings.get(position.symbol.as_str()) else {
                continue;
            };
            // Rule 5 / #3640: selected-mode rails cannot rewrite another live margin mode.
            if setting.margin_type.is_some() && setting.margin_type != position.margin_type {
                continue;
            }
            let leverage = match position.side {
                crate::model::PositionSide::Long => setting.buy_leverage,
                crate::model::PositionSide::Short => setting.sell_leverage,
            }
            .unwrap_or(setting.leverage);
            if leverage.is_finite() && leverage > 0.0 && position.leverage != leverage {
                position.leverage = leverage;
                self.changes.positions = true;
            }
        }
    }

    pub fn update_setting(&mut self, symbol: &str, update: impl FnOnce(&mut MarketSetting)) {
        let setting = self.settings.entry(symbol.into()).or_default();
        let before = *setting;
        update(setting);
        if *setting != before {
            self.changes.settings = true;
            #[cfg(feature = "metadata-freshness")]
            if let Some(metadata) = &mut self.metadata {
                metadata.changed(Some(symbol));
            }
        }
        self.sync_position_leverages();
    }
}

#[cfg(feature = "metadata-freshness")]
impl Store {
    fn metadata_state(&mut self) -> &mut crate::metadata::State {
        self.metadata.get_or_insert_with(Default::default)
    }

    pub fn begin_metadata(
        &mut self,
        symbol: &str,
        publish: bool,
        fallback: crate::metadata::Fallback,
    ) -> Result<crate::metadata::Token, crate::VenueError> {
        self.metadata_state().begin(symbol, publish, fallback)
    }

    pub fn metadata_eligible(&self, token: &crate::metadata::Token) -> bool {
        self.metadata
            .as_ref()
            .is_some_and(|metadata| metadata.eligible(token))
    }

    #[cfg(feature = "http-plans")]
    pub fn metadata_work(
        &self,
        key: &crate::metadata::WorkKey,
    ) -> Option<crate::engine::ExecutionHandle> {
        self.metadata.as_ref()?.lookup_work(key)
    }
    #[cfg(feature = "http-plans")]
    pub fn metadata_work_space(&self, symbol: &str) -> bool {
        self.metadata
            .as_ref()
            .is_none_or(|state| state.work_space(symbol))
    }
    #[cfg(feature = "http-plans")]
    pub fn metadata_executions(
        &self,
    ) -> Vec<(crate::metadata::Token, crate::engine::ExecutionHandle)> {
        self.metadata
            .as_ref()
            .map_or_else(Vec::new, |state| state.work_handles())
    }
    #[cfg(feature = "http-plans")]
    pub fn bind_metadata_work(
        &mut self,
        key: crate::metadata::WorkKey,
        handle: crate::engine::ExecutionHandle,
    ) -> Result<crate::metadata::Token, crate::VenueError> {
        self.metadata_state().bind_work(key, handle)
    }
    #[cfg(feature = "http-plans")]
    pub fn retire_metadata_work(&mut self, token: &crate::metadata::Token) {
        if let Some(state) = self.metadata.as_mut() {
            state.retire_work(token);
        }
    }

    pub fn metadata_observation(&mut self) -> crate::metadata::Observation {
        self.metadata_state().observation()
    }

    pub fn invalidate_metadata(&mut self, symbol: Option<&str>) {
        self.metadata_state().invalidate(symbol);
    }
    pub fn metadata_revision(&mut self) -> crate::metadata::Observation {
        self.metadata_state().revision()
    }
    pub fn metadata_revision_current(&self, stamp: &crate::metadata::Observation) -> bool {
        self.metadata
            .as_ref()
            .is_some_and(|state| state.revision_current(stamp))
    }

    /// A background read cannot overwrite a newer read or settings write.
    pub fn observe_setting(
        &mut self,
        symbol: &str,
        stamp: &crate::metadata::Observation,
        setting: crate::metadata::ObservedSetting,
    ) -> bool {
        if !self.metadata_state().observe(symbol, stamp) {
            return false;
        }
        self.settings.insert(symbol.into(), setting.0);
        self.changes.settings = true;
        true
    }

    pub fn metadata_write_started(
        &mut self,
        command: crate::CommandId,
        symbol: Option<&str>,
    ) -> Result<(), crate::VenueError> {
        self.metadata_state().write_started(command, symbol)
    }
    pub fn metadata_write_finished(&mut self, command: crate::CommandId) {
        if let Some(metadata) = self.metadata.as_mut() {
            metadata.write_finished(command);
        }
    }
    pub fn metadata_write_pending(&self, symbol: &str) -> bool {
        self.metadata
            .as_ref()
            .is_some_and(|metadata| metadata.write_pending(symbol))
    }

    /// Completes ownership and publishes a full validated proposal atomically.
    /// Native caches update before the separate engine-owned Plan terminal.
    pub fn finish_metadata(
        &mut self,
        token: &crate::metadata::Token,
        result: Result<crate::metadata::Proposal, crate::VenueError>,
    ) -> Option<crate::metadata::Resolution> {
        let symbol = self.metadata.as_ref()?.symbol(token)?.to_owned();
        let cached = self.setting(&symbol);
        let (completion, publication) = self.metadata.as_mut()?.complete(token, result, cached)?;
        if let Some(setting) = publication {
            self.settings.insert(symbol.into_boxed_str(), setting);
            self.changes.settings = true;
        }
        Some(completion)
    }
}

impl Store {
    pub fn hedged(&self) -> bool {
        self.hedged
    }

    pub fn set_hedged(&mut self, hedged: bool) {
        if hedged != self.hedged {
            self.hedged = hedged;
            self.changes.status = true;
        }
    }

    /// The venue knows this is a unified account (Bitget UTA); false while unknown.
    pub fn unified_account(&self) -> bool {
        self.unified_account
    }

    pub fn set_unified_account(&mut self, unified: bool) {
        self.unified_account = unified;
    }

    /// Open positions the venue holds behind a listed one with the same ID.
    pub fn second_positions(&self) -> &[SecondPosition] {
        &self.second_positions
    }

    pub fn set_second_positions(&mut self, positions: Vec<SecondPosition>) {
        self.second_positions = positions;
    }

    /// Change market rows in place (indexes and symbols must not change).
    pub fn update_markets(&mut self, mut update: impl FnMut(&mut Market)) {
        for market in &mut self.markets {
            update(market);
        }
        self.catalogue_changed();
    }

    /// Preserve venue-defined position identity when symbol/mode cannot derive it.
    pub fn retain_position_ids(&mut self) {
        if !self.position_ids {
            self.position_ids = true;
            self.changes.positions = true;
        }
    }

    pub fn loaded(&self) -> Loaded {
        self.loaded
    }

    pub fn latency(&self) -> Option<f64> {
        self.latency
    }

    pub fn set_latency(&mut self, latency: f64) {
        self.set_latency_sample(Some(latency));
    }

    pub(crate) fn set_latency_sample(&mut self, latency: Option<f64>) {
        if latency != self.latency {
            self.latency = latency;
            self.changes.status = true;
        }
    }

    pub(crate) fn set_loaded(&mut self, update: impl FnOnce(&mut Loaded)) {
        let before = self.loaded;
        update(&mut self.loaded);
        if !self.loaded.orders_stale {
            self.orders_stale_symbols.clear();
        }
        if self.loaded != before {
            self.changes.status = true;
        }
    }

    /// Every section, for a snapshot frame; change tracking is left alone.
    pub fn everything(&self) -> Pending {
        Pending {
            changes: Changes {
                markets: true,
                tickers_replaced: true,
                orders: true,
                positions: true,
                balance: true,
                settings: true,
                status: true,
            },
            ..Pending::default()
        }
    }

    /// Full private state, including an unflushed catalog needed for its indexes.
    /// Change tracking and public events are left alone.
    pub fn account_snapshot(&self) -> Pending {
        Pending {
            changes: Changes {
                markets: self.changes.markets,
                orders: true,
                positions: true,
                balance: true,
                settings: true,
                status: true,
                ..Changes::default()
            },
            ..Pending::default()
        }
    }

    /// A consumer dates a price by the change it receives, so one the venue keeps reporting
    /// unchanged would turn stale there. Only an edit or a stop needs it: orders and positions.
    fn take_ticker_references(&mut self) -> Vec<(u32, [f64; 3])> {
        const INTERVAL_MS: f64 = 1_000.0;
        let sent = self.references_sent_at.unwrap_or(f64::NEG_INFINITY);
        if self.clock - sent < INTERVAL_MS {
            return Vec::new();
        }
        let orders = self.orders.iter().map(|order| &order.symbol);
        let positions = self.positions.iter().map(|position| &position.symbol);
        let mut rows: Vec<_> = orders
            .chain(positions)
            .filter_map(|symbol| self.ticker_index(symbol))
            .collect();
        rows.sort_unstable();
        rows.dedup();
        let rows: Vec<_> = rows
            .into_iter()
            .filter_map(|index| {
                let seen = self.ticker_seen_at.get(index as usize)?;
                let untold = std::mem::take(&mut self.ticker_untold[index as usize]);
                let ages: [f64; 3] = std::array::from_fn(|slot| {
                    if untold & (1 << slot) != 0 && seen[slot].is_finite() {
                        (self.clock - seen[slot]).max(0.0)
                    } else {
                        f64::NAN
                    }
                });
                ages.iter()
                    .any(|age| !age.is_nan())
                    .then_some((index, ages))
            })
            .collect();
        if !rows.is_empty() {
            self.references_sent_at = Some(self.clock);
        }
        rows
    }

    /// These prices were seen again unchanged `at` (NaN: not). Never makes one older.
    pub(crate) fn see_references_again(&mut self, symbol: &str, at: [f64; 3]) {
        if let Some(index) = self.ticker_index(symbol)
            && let Some(seen) = self.ticker_seen_at.get_mut(index as usize)
        {
            for (seen, at) in seen.iter_mut().zip(at) {
                *seen = seen.max(at);
            }
        }
    }

    /// Drain change tracking for one frame.
    pub fn take_pending(&mut self) -> Pending {
        let mut changes = std::mem::take(&mut self.changes);
        if !changes.positions && (changes.tickers_replaced || !self.dirty_tickers.is_empty()) {
            // Refresh quote-valued position output when its conversion price changes.
            const MARK_CHANGED: u16 = 1 << 3;
            changes.positions = self.positions.iter().zip(&self.position_native_extras).any(
                |(position, native)| {
                    !native.imported[1]
                        && crate::position_output::coin_pnl_uses_mark(
                            position,
                            self.market(&position.symbol),
                            self.quantity_units,
                        )
                        && (changes.tickers_replaced
                            || self.ticker_index(&position.symbol).is_some_and(|index| {
                                self.ticker_masks[index as usize] & MARK_CHANGED != 0
                            }))
                },
            );
        }
        let mut ticker_deltas = std::mem::take(&mut self.ticker_deltas_spare);
        if !changes.tickers_replaced {
            ticker_deltas.reserve(self.dirty_tickers.len());
        }
        for index in self.dirty_tickers.drain(..) {
            let mask = std::mem::take(&mut self.ticker_masks[index as usize]);
            self.ticker_untold[index as usize] &= !((mask >> 2) as u8 & 0b111);
            // A replaced list already carries every value.
            if !changes.tickers_replaced {
                ticker_deltas.push((index, mask));
            }
        }
        let mut ticker_receipts = Vec::new();
        for (symbol, receipt) in &mut self.ticker_receipts {
            if let Some(reported) = receipt.take()
                && let Some(&index) = self.ticker_by_symbol.get(symbol)
            {
                ticker_receipts.push((index, reported));
            }
        }
        ticker_receipts.sort_unstable();
        Pending {
            changes,
            ticker_deltas,
            ticker_receipts,
            ticker_references: self.take_ticker_references(),
        }
    }

    /// Return drained row storage after its frame has finished serialization.
    pub(crate) fn recycle_pending(&mut self, mut pending: Pending) {
        pending.ticker_deltas.clear();
        self.ticker_deltas_spare = pending.ticker_deltas;
    }

    /// Capacity hint for a flush's public tables, before any section is written.
    pub(crate) fn frame_table_reservation(&self, pending: &Pending) -> (usize, usize) {
        let changes = &pending.changes;
        if changes.markets || changes.tickers_replaced {
            let market_bytes = if changes.markets {
                self.markets
                    .iter()
                    .map(|m| 116 + m.id.len() + m.symbol.len() + m.base.len() + m.quote.len())
                    .sum()
            } else {
                0
            };
            // Classification/product tables share the catalogue flush. Their
            // fixed columns must be reserved before any table can grow the buffer.
            #[cfg(any(test, feature = "product-semantics"))]
            let market_bytes = market_bytes
                + if changes.markets {
                    self.instrument_classifications
                        .as_ref()
                        .map_or(0, |rows| 16 + 16 * rows.len())
                        + self
                            .derivative_products
                            .as_ref()
                            .map_or(0, |rows| 16 + 44 * rows.len())
                } else {
                    0
                };
            let ticker_bytes = if changes.tickers_replaced {
                (108 + if self.export_ticker_observations {
                    32
                } else {
                    0
                }) * self.tickers.len()
            } else {
                0
            };
            (
                market_bytes + ticker_bytes + 128,
                if changes.markets {
                    4 * self.markets.len()
                } else {
                    0
                },
            )
        } else {
            (0, 0)
        }
    }

    /// Write one TICKER_RECEIPTS row per watched ticker the venue delivered. A last of
    /// zero is no price, so it never counts as a trade.
    pub(crate) fn write_ticker_receipts(
        &self,
        pending: &Pending,
        w: &mut FrameWriter<'_>,
        last_is_trade: impl Fn(&str) -> bool,
    ) {
        use crate::wire::ticker_receipt_flag;
        if pending.ticker_receipts.is_empty() {
            return;
        }
        w.begin(section::TICKER_RECEIPTS);
        for &(index, reported) in &pending.ticker_receipts {
            let ticker = &self.tickers[index as usize];
            let trade =
                ticker.last.is_finite() && ticker.last > 0. && last_is_trade(&ticker.symbol);
            w.u32(index);
            w.u32(
                (u32::from(trade) * ticker_receipt_flag::LAST_IS_TRADE)
                    | (u32::from(reported) * ticker_receipt_flag::LAST_REPORTED),
            );
        }
        w.end();
    }

    /// Write the drained changes as frame sections.
    pub fn write<'a>(&'a self, pending: &Pending, w: &mut FrameWriter<'a>) {
        let changes = &pending.changes;
        let (bytes, strings) = self.frame_table_reservation(pending);
        w.reserve_tables(bytes, strings);
        if changes.markets {
            self.write_markets(w);
            #[cfg(any(test, feature = "product-semantics"))]
            {
                self.write_instrument_classifications(w);
                self.write_derivative_products(w);
            }
            #[cfg(any(test, feature = "underlying-tokens"))]
            self.write_underlying_tokens(w);
            #[cfg(feature = "prediction")]
            self.write_prediction_markets(w);
        }
        if changes.tickers_replaced {
            self.write_tickers(w);
        } else if pending
            .ticker_deltas
            .iter()
            .any(|(_, mask)| mask & 0xfff != 0)
        {
            let revision = u16::from(
                pending
                    .ticker_deltas
                    .iter()
                    .any(|(_, mask)| mask & (1 << 11) != 0),
            );
            w.begin_revision(section::TICKER_DELTAS, revision);
            for &(index, mask) in &pending.ticker_deltas {
                let mask = mask & 0xfff;
                if mask == 0 {
                    continue;
                }
                let values = ticker_values(&self.tickers[index as usize]);
                w.f64s([index as f64, mask as f64]);
                for (bit, value) in values.iter().enumerate() {
                    if mask & (1 << bit) != 0 {
                        w.f64(*value);
                    }
                }
            }
            w.end();
        }
        if !pending.ticker_references.is_empty() {
            w.begin(section::TICKER_REFERENCES);
            for &(index, ages) in &pending.ticker_references {
                let symbol = w.string(&self.tickers[index as usize].symbol);
                w.u32(symbol);
                w.u32(0);
                w.f64s(ages);
            }
            w.end();
        }
        #[cfg(feature = "option-ticker-stream")]
        self.write_option_tickers(pending, w);
        if self.export_ticker_observations
            && (changes.tickers_replaced
                || pending
                    .ticker_deltas
                    .iter()
                    .any(|(_, mask)| mask & 0x7000 != 0))
        {
            w.begin(section::TICKER_OBSERVATIONS);
            if changes.tickers_replaced {
                for (index, times) in self.ticker_observed_at.iter().enumerate() {
                    w.f64(index as f64);
                    w.f64s(times.iter().copied());
                }
            } else {
                for &(index, mask) in &pending.ticker_deltas {
                    if mask & 0x7000 != 0 {
                        w.f64(index as f64);
                        w.f64s(self.ticker_observed_at[index as usize]);
                    }
                }
            }
            w.end();
        }
        if changes.orders {
            self.write_orders(w);
            // Directly after ORDERS: a segmenting host keeps the two together.
            // Nothing is written until a read has proven a cover.
            if self.read_covers.any() {
                self.write_orders_read(w);
            }
            for (token, account, symbols) in self.read_covers.causal_covers(self.clock) {
                w.begin(section::ORDERS_READ_TOKEN);
                w.proof_string(token);
                w.u32(u32::from(account));
                let mut symbols: Vec<_> = symbols.collect();
                symbols.sort_unstable();
                w.u32(symbols.len() as u32);
                for symbol in symbols {
                    w.proof_string(symbol);
                }
                w.end();
            }
        }
        if changes.positions {
            self.write_positions(w);
            #[cfg(any(test, feature = "product-semantics"))]
            self.write_position_greeks(w);
            #[cfg(feature = "prediction")]
            self.write_prediction_holdings(w);
        }
        if changes.balance {
            crate::balance_output::write(
                w,
                &self.balance,
                self.coin_balances.as_deref(),
                self.currency_balances.as_deref(),
            );
        }
        if changes.settings {
            self.write_settings(w);
        }
        // Every positions table carries the STATUS that governs its completeness, so a
        // receiver commits both together and revokes proof on a table that arrives alone.
        if changes.status || changes.positions {
            let l = self.loaded;
            let loaded = [
                (l.balance, loaded_flag::BALANCE),
                (l.orders, loaded_flag::ORDERS),
                (l.markets, loaded_flag::MARKETS),
                (l.tickers, loaded_flag::TICKERS),
                (l.positions, loaded_flag::POSITIONS),
                (self.positions_complete(), loaded_flag::POSITIONS_COMPLETE),
                (l.orders && l.orders_stale, loaded_flag::ORDERS_STALE),
                (
                    l.positions && l.positions_stale,
                    loaded_flag::POSITIONS_STALE,
                ),
            ]
            .iter()
            .filter(|(set, _)| *set)
            .fold(0, |bits, (_, flag)| bits | flag);
            w.begin(section::STATUS);
            let flags = if self.hedged {
                wire::status_flag::HEDGED
            } else {
                0
            };
            let flags = flags
                | if self.latency.is_some() {
                    wire::status_flag::LATENCY_MEASURED
                } else {
                    0
                };
            w.u32s([loaded, flags]);
            w.f64(self.latency.unwrap_or(0.0));
            w.end();
            let symbols = self.orders_stale_symbols();
            if !symbols.is_empty() {
                w.begin(section::ORDERS_STALE_SYMBOLS);
                w.u32(symbols.len() as u32);
                for symbol in symbols {
                    let symbol = w.string(symbol);
                    w.u32(symbol);
                }
                w.end();
            }
            let except = self.positions_complete_except();
            if !except.is_empty() {
                w.begin(section::POSITIONS_COMPLETE_EXCEPT);
                w.u32(except.len() as u32);
                for name in except {
                    let name = w.string(name);
                    w.u32(name);
                }
                w.end();
            }
        }
        if changes.status {
            if let Some(stats) = &self.public_message_stats {
                w.begin(section::PUBLIC_MESSAGE_HANDLER_STATS);
                w.u32s([stats.len() as u32, 1]);
                for ((group, topic), (subscribed, active, received)) in stats {
                    let topic = w.string(topic);
                    w.u32s([
                        u32::from(*group),
                        topic,
                        u32::from(*subscribed) | (u32::from(*active) << 1),
                        0,
                    ]);
                    w.f64(received.map_or(f64::NAN, |at| (self.clock - at).max(0.)));
                }
                w.end();
            }
            w.begin(section::REQUEST_STATS);
            w.u32s(self.request_stats);
            w.pad();
            w.end();
        }
    }

    fn market_ref(&self, symbol: &str) -> u32 {
        self.market_index(symbol).unwrap_or(wire::NONE)
    }

    #[cfg(any(test, feature = "product-semantics"))]
    fn write_instrument_classifications<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let Some(rows) = &self.instrument_classifications else {
            return;
        };
        w.begin(section::INSTRUMENT_CLASSIFICATIONS);
        w.u32(rows.len() as u32);
        w.u32s(rows.iter().map(|row| row.market));
        for row in rows {
            let refs = [
                row.symbol_type
                    .as_deref()
                    .map(|s| w.string(s))
                    .unwrap_or(wire::NONE),
                row.market_region
                    .as_deref()
                    .map(|s| w.string(s))
                    .unwrap_or(wire::NONE),
                row.underlying_ticker
                    .as_deref()
                    .map(|s| w.string(s))
                    .unwrap_or(wire::NONE),
            ];
            w.u32s(refs);
        }
        w.end();
    }

    #[cfg(any(test, feature = "underlying-tokens"))]
    fn write_underlying_tokens<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let Some(rows) = &self.underlying_tokens else {
            return;
        };
        w.begin(section::UNDERLYING_TOKENS);
        w.u32(rows.len() as u32);
        w.u32s(rows.iter().map(|row| row.market));
        for row in rows {
            let refs = [
                w.string(&row.name),
                w.optional_string(row.full_name.as_deref()),
            ];
            w.u32s(refs);
        }
        w.end();
    }

    #[cfg(any(test, feature = "product-semantics"))]
    fn write_derivative_products<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let Some(rows) = &self.derivative_products else {
            return;
        };
        w.begin(section::DERIVATIVE_PRODUCTS);
        w.u32(rows.len() as u32);
        w.u32s(rows.iter().map(|row| row.market));
        w.u32s(rows.iter().map(|row| match row.kind {
            ProductKind::Future => 1,
            ProductKind::Call => 2,
            ProductKind::Put => 3,
        }));
        for row in rows {
            let refs = [
                w.string(&row.underlying),
                w.optional_string(row.settlement_asset.as_deref()),
                w.optional_string(row.premium_asset.as_deref()),
                w.optional_string(row.style.as_deref()),
                w.optional_string(row.settlement.as_deref()),
            ];
            w.u32s(refs);
        }
        w.pad();
        w.f64s(
            rows.iter()
                .map(|row| crate::market_output::optional(row.expiry)),
        );
        w.f64s(
            rows.iter()
                .map(|row| crate::market_output::optional(row.strike)),
        );
        // Appended after the original columns, so older readers ignore them.
        w.f64s(
            rows.iter()
                .map(|row| crate::market_output::optional(row.settlement_price)),
        );
        for row in rows {
            let refs = [
                w.optional_string(row.chain.as_deref()),
                w.optional_string(row.index.as_deref()),
            ];
            w.u32s(refs);
        }
        w.end();
    }

    #[cfg(any(test, feature = "product-semantics"))]
    fn write_position_greeks<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let Some(rows) = &self.position_greeks else {
            return;
        };
        w.begin(section::POSITION_GREEKS);
        w.u32(rows.len() as u32);
        for row in rows {
            let refs = [w.string(&row.position_id), w.string(&row.greeks.units)];
            w.u32s(refs);
        }
        w.pad();
        // Unpublished is NaN. Rho and the convention codes trail the original four
        // columns, so a reader that predates them still finds its layout.
        for value in [0, 1, 2, 3, 4] {
            w.f64s(rows.iter().map(|row| {
                match value {
                    0 => row.greeks.delta,
                    1 => row.greeks.gamma,
                    2 => row.greeks.vega,
                    3 => row.greeks.theta,
                    _ => row.greeks.rho,
                }
                .unwrap_or(f64::NAN)
            }));
        }
        w.u32s(rows.iter().map(|row| match row.greeks.convention {
            crate::model::GreekConvention::Unmeasured => 0,
            crate::model::GreekConvention::BsQuote => 1,
            crate::model::GreekConvention::PaPremium => 2,
        }));
        w.pad();
        w.end();
    }

    #[cfg(feature = "prediction")]
    fn write_prediction_markets<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let Some(markets) = &self.prediction_markets else {
            return;
        };
        w.begin(section::PREDICTION_MARKETS);
        w.u32(markets.len() as u32);
        w.u32s(markets.iter().map(|market| market.market));
        for market in markets {
            let refs = [
                w.string(&market.condition_id),
                w.string(&market.outcome),
                w.string(&market.question),
                w.string(&market.description),
                w.string(&market.end_date),
                w.string(&market.slug),
            ];
            w.u32s(refs);
        }
        w.u32s(markets.iter().map(|market| u32::from(market.neg_risk)));
        w.pad();
        w.f64s(markets.iter().map(|market| market.tick_size));
        w.end();
    }

    #[cfg(feature = "prediction")]
    fn write_prediction_holdings<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let Some(holdings) = &self.prediction_holdings else {
            return;
        };
        w.begin(section::PREDICTION_HOLDINGS);
        w.u32(holdings.len() as u32);
        w.u32s(holdings.iter().map(|holding| holding.market));
        w.u32s(
            holdings
                .iter()
                .map(|holding| u32::from(holding.redeemable) | (u32::from(holding.mergeable) << 1)),
        );
        w.end();
    }

    fn write_markets<'a>(&'a self, w: &mut FrameWriter<'a>) {
        crate::market_output::write(&self.markets, self.quantity_units, w);
    }

    fn write_tickers<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let tickers = &self.tickers;
        let mid = tickers.iter().any(|ticker| ticker.mid_price.is_some());
        w.begin_revision(section::TICKERS, u16::from(mid));
        w.u32(tickers.len() as u32);
        w.u32s(tickers.iter().map(|t| self.market_ref(&t.symbol)));
        w.pad();
        for column in 0..if mid { wire::TICKER_COLUMNS } else { 11 } {
            w.f64s(tickers.iter().map(|t| ticker_values(t)[column]));
        }
        // Delisted symbols can remain in the venue's aggregate ticker stream.
        // Preserve their identities without inventing a tradeable market row.
        if mid
            || tickers
                .iter()
                .any(|ticker| self.market_index(&ticker.symbol).is_none())
        {
            for ticker in tickers {
                let symbol = w.string(&ticker.symbol);
                w.u32(symbol);
            }
            for ticker in tickers {
                let id = w.string(&ticker.id);
                w.u32(id);
            }
        }
        w.end();
    }

    #[cfg(feature = "option-ticker-stream")]
    fn write_option_tickers<'a>(&'a self, pending: &Pending, w: &mut FrameWriter<'a>) {
        if pending.changes.tickers_replaced {
            if self.option_tickers.is_empty() {
                return;
            }
            w.begin(section::OPTION_TICKERS);
            for (&row, quote) in &self.option_tickers {
                quote.write(row, w);
            }
        } else {
            if !pending
                .ticker_deltas
                .iter()
                .any(|&(_, mask)| mask & OPTION_TICKER_DIRTY != 0)
            {
                return;
            }
            w.begin(section::OPTION_TICKERS);
            for &(row, mask) in &pending.ticker_deltas {
                if mask & OPTION_TICKER_DIRTY != 0
                    && let Some(quote) = self.option_tickers.get(&row)
                {
                    quote.write(row, w);
                }
            }
        }
        w.end();
    }

    /// `ORDERS_READ` revision 1: the account cover (NaN when none), then each
    /// symbol's newer cover, on this writer's clock.
    fn write_orders_read<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let symbols: Vec<(&str, f64)> = self.read_covers.symbol_covers().collect();
        w.begin_revision(section::ORDERS_READ, 1);
        w.u32(symbols.len() as u32);
        w.pad();
        w.f64(self.read_covers.account().unwrap_or(f64::NAN));
        let refs: Vec<u32> = symbols.iter().map(|(symbol, _)| w.string(symbol)).collect();
        w.u32s(refs);
        w.pad();
        w.f64s(symbols.iter().map(|(_, sent)| *sent));
        w.end();
    }

    fn write_orders<'a>(&'a self, w: &mut FrameWriter<'a>) {
        crate::order_output::write(
            &self.orders,
            |symbol| self.market(symbol),
            |symbol| self.market_ref(symbol),
            self.quantity_units,
            w,
        );
    }

    fn write_settings<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let mut rows: Vec<_> = self
            .settings
            .iter()
            .filter_map(|(symbol, setting)| {
                crate::store_output::rails(setting)
                    .map(|rails| (self.market_ref(symbol), symbol, setting, rails))
            })
            .collect();
        rows.sort_unstable_by(|(a_index, a_symbol, _, _), (b_index, b_symbol, _, _)| {
            a_index.cmp(b_index).then(a_symbol.cmp(b_symbol))
        });
        w.begin_revision(section::SETTINGS, 1);
        w.u32(rows.len() as u32);
        w.u32s(rows.iter().map(|(market, _, _, _)| *market));
        w.u32s(
            rows.iter()
                .map(|(_, _, s, _)| s.margin_type.map_or(0, |m| m as u32 + 1)),
        );
        w.pad();
        w.f64s(rows.iter().map(|(_, _, s, _)| s.leverage));
        w.f64s(rows.iter().map(|(_, _, _, rails)| rails[0]));
        w.f64s(rows.iter().map(|(_, _, _, rails)| rails[1]));
        for (_, symbol, _, _) in &rows {
            let symbol = w.string(symbol);
            w.u32(symbol);
        }
        w.end();
    }

    /// The same independent native quantity/PnL evidence carried by POSITIONS.
    /// Host projections use this rather than reconstructing venue units.
    pub fn position_output_extras(&self, index: usize) -> Option<[Option<f64>; 2]> {
        let position = self.positions.get(index)?;
        let native = self.position_native_extras.get(index)?;
        if native.imported == [true; 2] {
            return Some(native.values);
        }
        let market = self
            .market_by_symbol
            .get(position.symbol.as_str())
            .map(|i| &self.markets[*i as usize]);
        let derived = crate::position_output::native_extras(position, market, self.quantity_units);
        Some(std::array::from_fn(|i| {
            if native.imported[i] {
                native.values[i]
            } else {
                derived[i]
            }
        }))
    }

    /// The quote-valued PnL POSITIONS publishes (AGT-391). Venue rows keep their
    /// native PnL internally; an imported row already holds the published value.
    pub fn public_unrealized_pnl(&self, index: usize) -> Option<f64> {
        let position = self.positions.get(index)?;
        if self.position_native_extras.get(index)?.imported[1] {
            return Some(position.unrealized_pnl);
        }
        let market = self
            .market_by_symbol
            .get(position.symbol.as_str())
            .map(|i| &self.markets[*i as usize]);
        let mark = self.ticker(&position.symbol).map(|t| t.mark);
        Some(crate::position_output::unrealized_pnl(
            position,
            market,
            self.quantity_units,
            mark,
        ))
    }

    /// Positions as published, for host projections that read rows directly.
    pub fn public_positions(&self) -> Vec<Position> {
        (0..self.positions.len())
            .map(|i| {
                let mut position = self.positions[i].clone();
                position.unrealized_pnl = self.public_unrealized_pnl(i).expect("position index");
                position
            })
            .collect()
    }

    fn write_positions<'a>(&'a self, w: &mut FrameWriter<'a>) {
        let positions = &self.positions;
        let pnl: Vec<_> = (0..positions.len())
            .map(|i| self.public_unrealized_pnl(i).expect("position index"))
            .collect();
        let extras: Vec<_> = (0..positions.len())
            .map(|i| self.position_output_extras(i).expect("position index"))
            .collect();
        w.begin_revision(section::POSITIONS, 2);
        w.u32(positions.len() as u32);
        w.u32s(positions.iter().map(|p| self.market_ref(&p.symbol)));
        w.u32s(positions.iter().zip(&extras).map(|(p, extra)| {
            wire::position_enums(p.side, p.margin_type, p.position_mode)
                | (u32::from(extra[0].is_some()) << 24)
                | (u32::from(extra[1].is_some()) << 25)
        }));
        w.pad();
        let sizing: [fn(&Position) -> f64; 3] = [
            |p| p.entry_price,
            |p| p.notional,
            |p| crate::position_output::display(p.leverage),
        ];
        let rest: [fn(&Position) -> f64; 5] = [
            |p| p.realized_pnl.filter(|v| v.is_finite()).unwrap_or(f64::NAN),
            |p| p.contracts,
            |p| crate::position_output::liquidation(p.liquidation_price).unwrap_or(f64::NAN),
            |p| p.margin_size.filter(|v| v.is_finite()).unwrap_or(f64::NAN),
            |p| p.last_update.filter(|v| v.is_finite()).unwrap_or(f64::NAN),
        ];
        for column in sizing {
            w.f64s(positions.iter().map(column));
        }
        w.f64s(pnl.iter().map(|v| crate::position_output::display(*v)));
        for column in rest {
            w.f64s(positions.iter().map(column));
        }
        w.f64s(extras.iter().map(|extra| extra[0].unwrap_or(f64::NAN)));
        w.f64s(extras.iter().map(|extra| extra[1].unwrap_or(f64::NAN)));
        for position in positions {
            let id = w.string(&position.id);
            w.u32(id);
        }
        for position in positions {
            let symbol = w.string(&position.symbol);
            w.u32(symbol);
        }
        w.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "metadata-freshness")]
    #[test]
    fn an_unrelated_read_terminal_does_not_allocate_metadata_state() {
        use crate::request_context::{Operation, Policy, RetryPolicy};
        use crate::{Action, Command, Cx, Engine, Event, Notice, Response, SocketId, Venue};
        struct Read;
        impl Venue for Read {
            type Pending = ();
            fn start(&mut self, _: &mut Cx<'_, ()>) {}
            fn on_command(&mut self, cx: &mut Cx<'_, ()>, _: Command) {
                let root = cx
                    .admit_http_command(Policy {
                        operation: Operation::Read,
                        credential: None,
                        timeout_ms: 20_000,
                        pacing: None,
                        retry: RetryPolicy::Never,
                    })
                    .unwrap();
                cx.done_context(&root, "[]".into()).unwrap();
            }
            fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: crate::TimerId) {}
            fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
            fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
            fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
            fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
            fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
            fn book(&self, _: &str) -> Option<&crate::book::Book> {
                None
            }
            fn books(&self) -> Box<dyn Iterator<Item = (&str, &crate::book::Book)> + '_> {
                Box::new(std::iter::empty())
            }
        }
        let mut engine: Engine<Read> = crate::test_support::seeded_engine(Read);
        assert!(engine.store().metadata.is_none());
        engine.handle(
            0.,
            Event::Command(Command::FetchCandles {
                command: 7,
                symbol: "BTCUSD".into(),
                interval: crate::model::Interval::M1,
                limit: Some(2),
                from_ms: None,
                to_ms: None,
            }),
        );
        let actions: Vec<_> = engine.drain_actions().collect();
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a,
                    Action::Notice(Notice::CommandDone { command: 7, result }) if result == "[]"
                ))
                .count(),
            1
        );
        assert!(engine.store().metadata.is_none());
    }

    fn snapshot_order(id: &str) -> Order {
        Order {
            id: id.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTC/USDT".into(),
            kind: crate::model::OrderType::Limit,
            side: crate::model::OrderSide::Buy,
            price: 10.0,
            amount: 2.0,
            filled: 0.0,
            remaining: 2.0,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.0,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }
    }

    #[test]
    fn lost_order_iteration_covers_pending_copies_and_respects_lifetime_and_cleanup() {
        let mut store = Store::default();
        store.set_orders(vec![snapshot_order("confirmed")]);
        store.set_orders(vec![snapshot_order("pending"), snapshot_order("visible")]);
        store.set_clock(10.);
        store.reset_account();
        let ids = |store: &Store| {
            let mut ids: Vec<_> = store.lost_orders().map(|order| order.id.clone()).collect();
            ids.sort();
            ids
        };
        assert_eq!(ids(&store), ["confirmed", "pending", "visible"]);
        store.upsert_order(snapshot_order("visible"));
        assert_eq!(ids(&store), ["confirmed", "pending"]);
        store.set_clock(LOST_ORDER_KEPT_MS);
        assert_eq!(ids(&store), ["pending"]);
        assert!(store.lost_order("confirmed").is_none());
        assert!(store.lost_order("pending").is_some());
        store.forget_lost_orders(&["pending"]);
        assert!(ids(&store).is_empty());
        assert!(store.lost_order("pending").is_none());
        assert!(store.order("visible").is_some());
    }

    #[test]
    fn visible_cancel_pins_adopt_reset_copies_without_counting_as_native_evidence() {
        let mut store = Store::default();
        store.set_orders(vec![snapshot_order("reset")]);
        store.reset_account();
        let mut ui = snapshot_order("reset");
        ui.price = 99.;
        assert!(store.keep_visible_cancel_order(1, &ui));
        assert_eq!(store.lost_order("reset").unwrap().price, 10.);
        assert!(store.keep_visible_cancel_order(2, &snapshot_order("ui-only")));
        assert!(store.lost_order("ui-only").is_some());
        let mut native: Vec<_> = store.lost_orders().map(|o| o.id.as_str()).collect();
        native.sort();
        assert_eq!(native, ["reset"]);

        store.forget_lost_orders(&["reset", "ui-only"]);
        assert!(store.lost_order("reset").is_none());
        assert!(store.lost_order("ui-only").is_none());
        assert!(store.visible_cancel_orders.is_empty());
    }

    #[test]
    fn capacity_eviction_leaves_bounded_evidence_for_a_day() {
        for pending in [false, true] {
            let mut store = Store::default();
            store.set_orders(vec![snapshot_order("first")]);
            store.reset_account();
            assert!(!store.lost_order_copies_evicted());
            store.set_clock(100.);
            if pending {
                store.upsert_order(snapshot_order("second"));
                store.reset_account();
            } else {
                store.set_orders(vec![]);
                store.set_orders(
                    (0..LOST_ORDERS_KEPT)
                        .map(|i| snapshot_order(&i.to_string()))
                        .collect(),
                );
                store.set_orders(vec![]);
            }
            assert!(store.lost_order("first").is_none());
            assert!(store.lost_order_copies_evicted());
            store.set_clock(100. + LOST_ORDER_KEPT_MS - 1.);
            assert!(store.lost_order_copies_evicted());
            store.set_clock(100. + LOST_ORDER_KEPT_MS);
            assert!(!store.lost_order_copies_evicted());
        }
    }

    #[test]
    fn account_reset_keeps_candidates_separate_until_orders_are_read() {
        let mut store = Store::default();
        store.set_orders(
            (0..LOST_ORDERS_KEPT)
                .map(|i| snapshot_order(&format!("lost-{i}")))
                .collect(),
        );
        let open: Vec<_> = (0..=LOST_ORDERS_KEPT)
            .map(|i| snapshot_order(&format!("open-{i}")))
            .collect();
        store.set_orders(open.clone());
        store.reset_account();
        assert_eq!(store.lost_orders.len(), LOST_ORDERS_KEPT);
        assert_eq!(store.reset_orders.len(), open.len());
        for i in 0..LOST_ORDERS_KEPT {
            assert!(store.lost_order(&format!("lost-{i}")).is_some());
        }
        store.set_orders(open);
        assert_eq!(store.lost_orders.len(), LOST_ORDERS_KEPT);
        assert!(store.reset_orders.is_empty());
        for i in 0..LOST_ORDERS_KEPT {
            assert!(store.lost_order(&format!("lost-{i}")).is_some());
        }

        // Truly omitted rows still obey the ordinary oldest-first bound.
        store.reset_account();
        store.set_orders(vec![]);
        assert_eq!(store.lost_orders.len(), LOST_ORDERS_KEPT);
        assert!(store.lost_order("lost-63").is_none());
        assert!(store.lost_order("open-0").is_none());
        assert!(store.lost_order("open-1").is_some());
        assert!(store.lost_order("open-64").is_some());
    }

    #[test]
    fn reset_candidates_follow_partial_fills_and_terminal_evidence() {
        let mut store = Store::default();
        store.set_orders(vec![
            snapshot_order("partial"),
            snapshot_order("relisted"),
            snapshot_order("removed"),
        ]);
        store.reset_account();
        assert!(!store.update_order("partial", |order| {
            order.filled = 1.;
            order.remaining = 1.;
        }));
        assert_eq!(store.lost_order("partial").unwrap().remaining, 1.);
        store.set_order_status("partial", OrderStatus::Canceling);
        assert!(store.lost_order("partial").is_some());
        store.set_order_status("partial", OrderStatus::Closed);
        assert!(store.lost_order("partial").is_none());
        store.upsert_order(snapshot_order("relisted"));
        assert!(store.lost_order("relisted").is_none());
        store.remove_orders(&["removed"]);
        assert!(store.reset_orders.is_empty());
        store.set_orders(vec![]);
        assert!(store.lost_order("partial").is_none());
        assert!(store.lost_order("removed").is_none());
    }

    #[test]
    fn repeated_resets_bound_candidates_without_refreshing_their_expiry() {
        let mut store = Store::default();
        store.set_orders(vec![snapshot_order("confirmed")]);
        store.set_orders(vec![]);
        for i in 0..100 {
            store.upsert_order(snapshot_order(&format!("pending-{i}")));
            store.reset_account();
            assert_eq!(store.reset_orders.len(), 1);
            assert!(store.lost_order("confirmed").is_some());
        }
        store.set_clock(LOST_ORDER_KEPT_MS - 1.);
        store.reset_account();
        store.set_orders(vec![]);
        assert!(store.lost_order("pending-99").is_some());
        store.set_clock(LOST_ORDER_KEPT_MS);
        assert!(store.lost_order("pending-99").is_none());
        assert!(store.lost_order("confirmed").is_none());
    }

    #[test]
    fn a_snapshot_dropping_an_open_row_keeps_it_as_lost_for_a_bounded_day() {
        let mut store = Store::default();
        let mut done = snapshot_order("done");
        done.status = OrderStatus::Canceled;
        store.set_orders(vec![snapshot_order("open"), done, snapshot_order("back")]);
        assert!(
            store.lost_order("open").is_none(),
            "a listed row is not lost"
        );
        store.set_orders(vec![]);
        assert_eq!(
            store.lost_order("open").map(|o| o.symbol.as_str()),
            Some("BTC/USDT")
        );
        assert!(
            store.lost_order("done").is_none(),
            "a finished row is not lost"
        );
        store.set_orders(vec![snapshot_order("back")]);
        assert!(
            store.lost_order("back").is_none(),
            "a relisted row is not lost"
        );
        store.remove_orders(&["back"]);
        assert!(
            store.lost_order("back").is_none(),
            "a removed row is gone, not lost"
        );
        store.set_orders(
            (0..LOST_ORDERS_KEPT)
                .map(|i| snapshot_order(&i.to_string()))
                .collect(),
        );
        store.set_orders(vec![]);
        assert!(
            store.lost_order("open").is_none(),
            "only the latest are kept"
        );
        assert!(store.lost_order("0").is_some());
        store.set_clock(LOST_ORDER_KEPT_MS);
        assert!(
            store.lost_order("0").is_none(),
            "a day later it is forgotten"
        );
    }

    #[test]
    fn review_b_a_lost_row_known_filled_after_relisting_is_not_kept() {
        let mut store = Store::default();
        store.set_orders(vec![snapshot_order("a")]);
        store.set_orders(vec![]);
        assert!(store.lost_order("a").is_some());
        // The order is relisted by a stream update, then known filled.
        let mut filled = snapshot_order("a");
        filled.status = OrderStatus::Closed;
        filled.filled = 2.0;
        store.upsert_order(filled);
        store.set_orders(vec![]);
        assert!(
            store.lost_order("a").is_none(),
            "a row known filled resurfaces as an open lost row: {:?}",
            store.lost_order("a").map(|o| o.status)
        );
    }

    #[test]
    fn review_b_a_relisted_row_removed_as_finished_is_not_kept() {
        let mut store = Store::default();
        store.set_orders(vec![snapshot_order("a")]);
        store.set_orders(vec![]);
        store.upsert_order(snapshot_order("a"));
        store.remove_orders(&["a"]);
        assert!(
            store.lost_order("a").is_none(),
            "remove_orders must not resurrect the stale open copy"
        );
    }

    #[test]
    fn review_a_a_kept_order_later_known_finished_or_removed_is_forgotten() {
        let lost = |store: &mut Store| {
            store.set_orders(vec![snapshot_order("x")]);
            store.set_orders(vec![]);
            assert!(store.lost_order("x").is_some());
        };
        let mut closed = snapshot_order("x");
        closed.status = OrderStatus::Closed;
        // Dropped, filled by a live update, dropped again.
        let mut store = Store::default();
        lost(&mut store);
        store.upsert_order(closed.clone());
        store.set_orders(vec![]);
        assert!(store.lost_order("x").is_none());
        // Dropped, filled, then removed as finished.
        let mut store = Store::default();
        lost(&mut store);
        store.upsert_order(closed);
        store.remove_orders(&["x"]);
        assert!(store.lost_order("x").is_none());
        // Dropped, then removed: the venue says it is gone.
        let mut store = Store::default();
        lost(&mut store);
        store.remove_orders(&["x"]);
        assert!(store.lost_order("x").is_none());
        // The engine's own Canceling mark, with no row, keeps the copy for a retry.
        let mut store = Store::default();
        lost(&mut store);
        assert!(!store.set_order_status("x", OrderStatus::Canceling));
        assert!(store.lost_order("x").is_some());
        // A partial fill with no row keeps the remainder cancellable, at its new size.
        assert!(!store.update_order("x", |order| order.filled = 1.0));
        assert_eq!(store.lost_order("x").map(|order| order.filled), Some(1.0));
        // A full fill, or any end, forgets it.
        assert!(!store.update_order("x", |order| order.filled = 2.0));
        assert!(store.lost_order("x").is_none());
        for status in [OrderStatus::Closed, OrderStatus::Canceled] {
            let mut store = Store::default();
            lost(&mut store);
            assert!(!store.set_order_status("x", status));
            assert!(store.lost_order("x").is_none(), "{status:?}");
        }
    }

    #[test]
    fn review_b_a_no_row_terminal_status_forgets_the_kept_copy() {
        for status in [OrderStatus::Closed, OrderStatus::Canceled] {
            let mut store = Store::default();
            store.set_orders(vec![snapshot_order("x")]);
            store.set_orders(vec![]);
            // A venue stream reports it finished while the store lists no row.
            store.set_order_status("x", status);
            assert!(
                store.lost_order("x").is_none(),
                "{status:?} left the open copy cancellable"
            );
        }
    }

    /// TEAL-289: a cancel's Unknown or refused answer restores a dropped size-0
    /// whole-position stop to Open; its copy stays cancellable until it triggers or ends.
    #[test]
    fn a_restored_whole_position_stop_keeps_its_kept_copy() {
        let mut stop = snapshot_order("x");
        stop.amount = 0.0;
        stop.remaining = 0.0;
        let mut store = Store::default();
        store.set_orders(vec![stop]);
        store.set_orders(vec![]);
        assert!(!store.set_order_status("x", OrderStatus::Canceling));
        assert!(!store.set_order_status("x", OrderStatus::Open));
        assert_eq!(
            store.lost_order("x").map(|order| order.status),
            Some(OrderStatus::Open)
        );
        assert!(!store.update_order("x", |order| order.filled = 1.0));
        assert!(store.lost_order("x").is_none(), "a fill still ends it");
    }

    /// Read covers (docs/plans/RUST_FRAME_FED_READ_COVER.md §2, H5 H8 H9 H10).
    mod read_covers {
        use super::*;
        use crate::order_read_cover::{OrderReadMark, OrderReadScope};

        const ACCOUNT: OrderReadScope<'static> = OrderReadScope::Account {
            key: "all",
            account: &["all"],
        };

        fn row(id: &str, symbol: &str) -> Order {
            Order {
                symbol: symbol.into(),
                ..snapshot_order(id)
            }
        }

        fn release(store: &Store, sent: f64) -> OrderReadMark {
            OrderReadMark {
                seq: store.order_read_sequence(),
                sent,
                epoch: 0,
            }
        }

        #[test]
        fn orders_keep_their_place_whatever_order_a_read_lists_them_in() {
            let ids = |store: &Store| -> Vec<String> {
                store.orders().iter().map(|o| o.id.clone()).collect()
            };
            let mut store = Store::default();
            store.set_orders(vec![row("1", "BTC"), row("2", "ETH"), row("3", "BTC")]);
            store.set_orders(vec![row("3", "BTC"), row("2", "ETH"), row("1", "BTC")]);
            assert_eq!(ids(&store), ["1", "2", "3"]);
            // One symbol's read replaces its rows where they are.
            let read = release(&store, 1.);
            let btc = OrderReadScope::Symbols(&["BTC"]);
            let rows = vec![row("4", "BTC"), row("3", "BTC"), row("1", "BTC")];
            store.commit_orders_read(read, btc, |_| false, rows, &[]);
            assert_eq!(ids(&store), ["1", "2", "3", "4"]);
            store.reset_account();
            store.set_orders(vec![row("5", "BTC"), row("4", "BTC"), row("2", "ETH")]);
            assert_eq!(ids(&store), ["2", "4", "5"]);
        }

        #[cfg(feature = "order-locks")]
        #[test]
        fn orders_read_token_requires_a_post_ask_commit() {
            const TOKEN: &str = "01234567-89ab-4def-8123-456789abcdef-000000000002";
            let mut store = Store::default();
            let before_ask = release(&store, 2_999.);
            store.set_orders_read_token(1, TOKEN.to_owned(), None);
            assert_eq!(
                store.commit_orders_read(before_ask, ACCOUNT, |_| true, vec![], &[]),
                Some(vec![])
            );
            assert!(
                store
                    .read_covers
                    .causal_covers(store.clock)
                    .next()
                    .is_none()
            );

            let after_ask = OrderReadMark {
                epoch: 1,
                ..release(&store, 3_000.)
            };
            let btc = OrderReadScope::Symbols(&["BTC"]);
            assert_eq!(
                store.commit_orders_read(after_ask, btc, |_| false, vec![], &[]),
                Some(vec![])
            );
            let (token, account, symbols) =
                store.read_covers.causal_covers(store.clock).next().unwrap();
            assert_eq!(token, TOKEN);
            assert!(!account);
            assert_eq!(symbols.collect::<Vec<_>>(), ["BTC"]);
        }

        #[cfg(feature = "order-locks")]
        #[test]
        fn stream_removal_publishes_orders_without_the_read_token() {
            let mut store = Store::default();
            store.set_orders_read_token(
                1,
                "01234567-89ab-4def-8123-456789abcdef-000000000002".into(),
                None,
            );
            let read = OrderReadMark {
                epoch: 1,
                ..release(&store, 1.)
            };
            store.commit_orders_read(read, ACCOUNT, |_| true, vec![row("stop", "BTC")], &[]);

            let drained_sections = |store: &mut Store| {
                let pending = store.take_pending();
                let mut writer = FrameWriter::new(Vec::new(), 2.);
                store.write(&pending, &mut writer);
                crate::wire::sections(&writer.finish())
                    .map(|(kind, _)| kind)
                    .filter(|kind| *kind != section::STRINGS)
                    .collect::<Vec<_>>()
            };
            assert!(drained_sections(&mut store).contains(&section::ORDERS_READ_TOKEN));
            // a native host's algos read the same cover beside the same rows (TEAL-1002)
            let covers = store.orders_read_covers();
            assert_eq!(
                covers.iter().map(|c| c.token.as_str()).collect::<Vec<_>>(),
                ["01234567-89ab-4def-8123-456789abcdef-000000000002"]
            );
            assert!(covers[0].covers("BTC") && covers[0].covers("ETH"));
            store.remove_orders(&["stop"]);
            assert!(
                store.orders_read_covers().is_empty(),
                "any symbol's row change withdraws an account read's cover, ETH's too"
            );
            let delta = drained_sections(&mut store);
            assert!(store.orders().is_empty());
            assert!(delta.contains(&section::ORDERS));
            assert!(delta.contains(&section::ORDERS_READ));
            assert!(!delta.contains(&section::ORDERS_READ_TOKEN));

            store.reset_account();
            let read = OrderReadMark {
                epoch: 2,
                ..release(&store, 3.)
            };
            store.commit_orders_read(read, ACCOUNT, |_| true, vec![], &[]);
            assert!(!drained_sections(&mut store).contains(&section::ORDERS_READ_TOKEN));
        }

        #[cfg(feature = "order-locks")]
        #[test]
        fn a_new_namespace_keeps_an_older_in_flight_symbols_proof() {
            const BTC: &str = "01234567-89ab-4def-8123-456789abcdef-000000000001";
            const ETH: &str = "11234567-89ab-4def-8123-456789abcdef-000000000001";
            let mut store = Store::default();
            assert!(store.set_orders_read_token(1, BTC.into(), Some(&["BTC".into()])));
            let btc = OrderReadMark {
                epoch: 1,
                ..release(&store, 1.)
            };
            assert!(store.set_orders_read_token(2, ETH.into(), Some(&["ETH".into()])));
            store.commit_orders_read(
                btc,
                OrderReadScope::Symbols(&["BTC"]),
                |_| true,
                vec![],
                &[],
            );
            assert!(!store.set_orders_read_token(2, ETH.into(), None));
            let covers = store.orders_read_covers();
            assert_eq!(covers.len(), 1, "ETH's read has not landed");
            assert!(covers[0].covers("BTC") && !covers[0].covers("ETH"));
            let later_btc = OrderReadMark {
                epoch: 2,
                ..release(&store, 2.)
            };
            store.commit_orders_read(
                later_btc,
                OrderReadScope::Symbols(&["BTC"]),
                |_| true,
                vec![],
                &[],
            );
            assert_eq!(store.read_covers.causal_covers(store.clock).count(), 1);
            let eth = OrderReadMark {
                epoch: 2,
                ..release(&store, 2.)
            };
            store.commit_orders_read(
                eth,
                OrderReadScope::Symbols(&["ETH"]),
                |_| true,
                vec![],
                &[],
            );
            let covers: Vec<_> = store
                .read_covers
                .causal_covers(store.clock)
                .map(|(token, _, symbols)| (token, symbols.collect::<Vec<_>>()))
                .collect();
            assert_eq!(covers.len(), 2);
            assert_eq!(covers[0], (ETH, vec!["ETH"]));
            assert_eq!(covers[1], (BTC, vec!["BTC"]));
            drop(covers);

            let account = OrderReadMark {
                epoch: 2,
                ..release(&store, 3.)
            };
            store.commit_orders_read(account, ACCOUNT, |_| true, vec![], &[]);
            let (token, account, symbols) =
                store.read_covers.causal_covers(store.clock).next().unwrap();
            assert_eq!(token, ETH);
            assert!(!account);
            assert_eq!(symbols.collect::<Vec<_>>(), ["ETH"]);
            assert!(
                store
                    .read_covers
                    .causal_covers(4. * crate::engine::ORDERS_REFRESH_DEADLINE_MS)
                    .next()
                    .is_none()
            );
        }

        fn ids(store: &Store) -> Vec<&str> {
            store
                .orders()
                .iter()
                .map(|order| order.id.as_str())
                .collect()
        }

        fn sections(store: &mut Store) -> Vec<u16> {
            let pending = store.account_snapshot();
            let mut w = FrameWriter::new(Vec::new(), 0.);
            store.write(&pending, &mut w);
            crate::wire::sections(&w.finish())
                .map(|(kind, _)| kind)
                .filter(|kind| *kind != section::STRINGS)
                .collect()
        }

        #[test]
        fn a_scoped_read_does_not_promote_unrelated_reset_candidates() {
            let mut store = Store::default();
            store.set_orders(vec![row("confirmed", "BTC")]);
            store.set_orders(
                (0..64)
                    .map(|i| row(&format!("pending-{i}"), "BTC"))
                    .collect(),
            );
            store.reset_account();
            let read = release(&store, 1.);
            assert_eq!(
                store.commit_orders_read(
                    read,
                    OrderReadScope::Symbols(&["ETH"]),
                    |_| false,
                    vec![row("new", "ETH")],
                    &[]
                ),
                Some(vec![])
            );
            assert!(store.lost_order("confirmed").is_some());
            assert_eq!(store.lost_orders.len(), 1);
            assert_eq!(store.reset_orders.len(), 64);
            store.set_orders(
                (0..64)
                    .map(|i| row(&format!("pending-{i}"), "BTC"))
                    .collect(),
            );
            assert!(store.lost_order("confirmed").is_some());
            assert!(store.reset_orders.is_empty());
        }

        // H8: an old read (sent 0) misses the write; a fresh read (sent 5) finds
        // the order; the old one lands last and must neither remove it nor move
        // the cover. Every output after it still carries the order and cover 5.
        #[test]
        fn an_older_read_landing_after_a_fresh_one_neither_removes_the_found_order_nor_lowers_the_cover()
         {
            let mut store = Store::default();
            let old = release(&store, 0.);
            let fresh = release(&store, 5.);
            let found = vec![row("lost", "BTC")];
            assert_eq!(
                store.commit_orders_read(fresh, ACCOUNT, |_| true, found, &[]),
                Some(vec![])
            );
            assert_eq!(store.read_covers.account(), Some(5.));
            assert_eq!(
                store.commit_orders_read(old, ACCOUNT, |_| true, vec![], &[]),
                None
            );
            assert_eq!(ids(&store), ["lost"]);
            assert_eq!(store.read_covers.account(), Some(5.));
            assert_eq!(
                sections(&mut store)[..2],
                [section::ORDERS, section::ORDERS_READ],
                "a snapshot carries the order and its cover, together"
            );
        }

        // H10: a read released at 5000 and a stream row at the same millisecond,
        // after it. Ordered by sequence, the read is refused for that symbol.
        #[test]
        fn a_stream_row_after_a_reads_release_at_the_same_millisecond_refuses_that_read() {
            let mut store = Store::default();
            let read = release(&store, 5_000.);
            store.upsert_order(row("streamed", "BTC"));
            assert_eq!(
                store.commit_orders_read(read, ACCOUNT, |_| true, vec![], &[]),
                Some(vec!["BTC".to_owned()])
            );
            assert_eq!(ids(&store), ["streamed"], "the stream row stays");
            assert_eq!(
                store.read_covers.account(),
                None,
                "a refused read proves nothing"
            );
            // The same read, released after that row: it speaks for it.
            let after = release(&store, 5_000.);
            assert_eq!(
                store.commit_orders_read(after, ACCOUNT, |_| true, vec![], &[]),
                Some(vec![])
            );
            assert!(store.orders().is_empty());
            assert_eq!(store.read_covers.account(), Some(5_000.));
        }

        // A missing row never erases the proof: a stream row added then removed
        // after a read's release still refuses that read's copy of it, and an
        // empty full replacement refuses the whole read.
        #[test]
        fn provenance_outlives_removed_rows_and_empty_replacements() {
            let mut store = Store::default();
            let read = release(&store, 1.);
            store.upsert_order(row("gone", "BTC"));
            store.remove_orders(&["gone"]);
            assert_eq!(
                store.commit_orders_read(read, ACCOUNT, |_| true, vec![row("gone", "BTC")], &[]),
                Some(vec!["BTC".to_owned()])
            );
            assert!(store.orders().is_empty(), "the removed row is not re-added");
            let read = release(&store, 2.);
            store.set_orders(Vec::new());
            assert_eq!(
                store.commit_orders_read(read, ACCOUNT, |_| true, vec![row("stale", "ETH")], &[]),
                None
            );
            assert!(store.orders().is_empty());
        }

        // H9: an account cover is the oldest send across its scopes.
        #[test]
        fn an_account_cover_is_the_oldest_send_across_its_scopes() {
            let scopes: &[&str] = &["core", "dex"];
            let core = OrderReadScope::Account {
                key: "core",
                account: scopes,
            };
            let dex = OrderReadScope::Account {
                key: "dex",
                account: scopes,
            };
            let mut store = Store::default();
            let old_dex = release(&store, 0.);
            let fresh_core = release(&store, 5.);
            let is_dex = |symbol: &str| symbol.starts_with("xyz:");
            store.commit_orders_read(fresh_core, core, |s| !is_dex(s), vec![], &[]);
            assert_eq!(
                store.read_covers.account(),
                None,
                "one scope is not the account"
            );
            store.commit_orders_read(old_dex, dex, is_dex, vec![], &[]);
            assert_eq!(
                store.read_covers.account(),
                Some(0.),
                "never the last scope's send"
            );
            assert_eq!(store.read_covers.cover("xyz:TSLA"), Some(0.));
        }

        // H5: per-symbol reads move only their own symbols' covers, across
        // flushes, and an older one landing late is refused.
        #[test]
        fn per_symbol_reads_never_become_an_account_cover() {
            let mut store = Store::default();
            let eth = OrderReadScope::Symbols(&["ETH"]);
            let early = release(&store, 1.);
            store.commit_orders_read(early, eth, |_| false, vec![], &[]);
            store.take_pending();
            let late_sent_early = release(&store, 2.);
            let next = release(&store, 500.);
            store.commit_orders_read(next, eth, |_| false, vec![], &[]);
            assert_eq!(store.read_covers.account(), None);
            assert_eq!(store.read_covers.cover("ETH"), Some(500.));
            assert_eq!(store.read_covers.cover("BTC"), None);
            assert_eq!(
                store.commit_orders_read(
                    late_sent_early,
                    eth,
                    |_| false,
                    vec![row("stale", "ETH")],
                    &[]
                ),
                Some(vec!["ETH".to_owned()])
            );
            assert!(store.orders().is_empty());
            assert_eq!(store.read_covers.cover("ETH"), Some(500.));
        }

        // codex-hcmq3f (#3004): rows wiped by an account reset take their cover
        // with them, and nothing goes out claiming it.
        #[test]
        fn an_account_reset_clears_every_cover() {
            let mut store = Store::default();
            let read = release(&store, 3.);
            store.commit_orders_read(read, ACCOUNT, |_| true, vec![row("a", "BTC")], &[]);
            assert_eq!(store.read_covers.account(), Some(3.));
            store.reset_account();
            assert_eq!(store.read_covers.account(), None);
            assert_eq!(store.read_covers.cover("BTC"), None);
            assert!(!sections(&mut store).contains(&section::ORDERS_READ));
            // A read released before the reset cannot restore it.
            assert_eq!(
                store.commit_orders_read(read, ACCOUNT, |_| true, vec![], &[]),
                None
            );
        }

        // codex-hcmq3f (#3004): a row added and removed after the release
        // leaves no row to name it, yet the empty read is still refused for it.
        #[test]
        fn an_empty_read_is_refused_for_a_symbol_added_and_removed_after_its_release() {
            let mut store = Store::default();
            let read = release(&store, 1.);
            store.upsert_order(row("brief", "BTC"));
            store.remove_orders(&["brief"]);
            assert_eq!(
                store.commit_orders_read(read, ACCOUNT, |_| true, vec![], &[]),
                Some(vec!["BTC".to_owned()])
            );
            assert_eq!(store.read_covers.account(), None, "not a clean read");
        }

        // codex-hcmq3f (#3005): rows a read could not map commit as they are,
        // but prove nothing: an unmapped row with no market blocks the account
        // cover, and a known symbol's blocks only that symbol's.
        #[test]
        fn unproven_rows_commit_but_prove_no_cover() {
            let mut store = Store::default();
            let read = release(&store, 1_000.);
            assert_eq!(
                store.commit_orders_read(
                    read,
                    ACCOUNT,
                    |_| true,
                    vec![row("ok", "ETH")],
                    &[String::new()]
                ),
                Some(vec![])
            );
            assert_eq!(ids(&store), ["ok"], "healthy rows still publish");
            assert_eq!(store.read_covers.account(), None);
            let symbols = OrderReadScope::Symbols(&["BTC", "ETH"]);
            let read = release(&store, 2_000.);
            store.commit_orders_read(read, symbols, |_| false, vec![], &["BTC".to_owned()]);
            assert_eq!(store.read_covers.cover("BTC"), None);
            assert_eq!(store.read_covers.cover("ETH"), Some(2_000.));
        }

        // A preview refuses exactly what the commit then refuses, and changes
        // nothing on the way.
        #[test]
        fn a_refusal_preview_matches_its_commit_and_changes_nothing() {
            let mut store = Store::default();
            let read = release(&store, 1.);
            store.upsert_order(row("streamed", "BTC"));
            let rows = vec![row("eth", "ETH")];
            let before = store.order_read_sequence();
            let preview = store.orders_read_refusals(read, ACCOUNT, |_| true, &rows);
            assert_eq!(preview, Some(vec!["BTC".to_owned()]));
            assert_eq!(store.order_read_sequence(), before);
            assert_eq!(
                store.commit_orders_read(read, ACCOUNT, |_| true, rows, &[]),
                preview
            );
        }

        // Until a read proves a cover, no output changes.
        #[test]
        fn no_cover_writes_no_section() {
            let mut store = Store::default();
            store.upsert_order(row("a", "BTC"));
            // Rule 5: 7b723d8837 adds native requestStats section 35 to snapshots.
            assert_eq!(
                sections(&mut store),
                [
                    section::ORDERS,
                    section::POSITIONS,
                    section::BALANCE,
                    section::SETTINGS,
                    section::STATUS,
                    section::REQUEST_STATS
                ]
            );
        }
    }

    #[test]
    fn order_snapshot_admission_rejects_before_native_rows_readiness_and_dirty_state() {
        use std::cell::Cell;
        let mut store = Store::default();
        let stale = store.begin_orders_snapshot().unwrap();
        store.invalidate_order_snapshots();
        let native = Cell::new(7);
        assert!(!store.commit_orders_snapshot([stale], |_| {
            native.set(0);
            vec![]
        }));
        assert_eq!(native.get(), 7);
        assert!(!store.loaded().orders);
        assert!(!store.changes.orders && !store.changes.status);
        let token = store.begin_orders_snapshot().unwrap();
        let mut moved = Box::new(store);
        assert!(moved.orders_snapshot_current(&token));
        let mut foreign = Store::default();
        let other = foreign.begin_orders_snapshot().unwrap();
        assert!(!moved.commit_orders_snapshot([token, other], |_| {
            native.set(0);
            vec![]
        }));
        assert_eq!(native.get(), 7);
        assert!(!moved.loaded().orders);
        assert!(!moved.changes.orders && !moved.changes.status);
        assert!(!moved.commit_orders_snapshot([], |_| {
            native.set(0);
            vec![]
        }));
        let fresh = moved.begin_orders_snapshot().unwrap();
        moved.exhaust_order_snapshots_for_test();
        assert!(!moved.commit_orders_snapshot([fresh], |_| {
            native.set(0);
            vec![]
        }));
        moved.invalidate_order_snapshots();
        assert!(moved.begin_orders_snapshot().is_none());
        assert_eq!(native.get(), 7);
        // Accepted writes remain possible after exhaustion.
        moved.set_orders(vec![snapshot_order("accepted")]);
        assert!(moved.order("accepted").is_some());
    }

    #[test]
    fn sibling_snapshots_remain_current_and_fresh_empty_snapshots_clear_rows() {
        let mut store = Store::default();
        let native_commits = std::cell::Cell::new(0);
        let first = store.begin_orders_snapshot().unwrap();
        let sibling = store.begin_orders_snapshot().unwrap();
        let joint_a = store.begin_orders_snapshot().unwrap();
        let joint_b = store.begin_orders_snapshot().unwrap();
        assert!(store.commit_orders_snapshot([first], |current| {
            assert!(current.is_empty());
            native_commits.set(native_commits.get() + 1);
            vec![snapshot_order("seed")]
        }));
        assert_eq!(native_commits.get(), 1);
        assert!(store.order("seed").is_some());
        assert!(store.orders_snapshot_current(&sibling));
        assert!(store.commit_orders_snapshot([sibling], |current| {
            assert_eq!(current[0].id, "seed");
            vec![]
        }));
        assert!(store.orders().is_empty());
        assert!(store.loaded().orders);
        store.take_pending();
        assert!(store.commit_orders_snapshot([joint_a, joint_b], |_| vec![]));
        assert!(store.changes.orders);
        let stale = store.begin_orders_snapshot().unwrap();
        store.invalidate_order_snapshots();
        store.set_orders(vec![snapshot_order("newer")]);
        store.take_pending();
        assert!(!store.commit_orders_snapshot([stale], |_| panic!("stale native effect")));
        assert!(store.order("newer").is_some());
        assert!(!store.changes.orders && !store.changes.status);
    }

    fn word(payload: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(payload[at..at + 4].try_into().unwrap())
    }

    fn frame_string(frame: &[u8], reference: u32) -> &str {
        let strings = wire::sections(frame)
            .find(|(kind, _)| *kind == section::STRINGS)
            .unwrap()
            .1;
        let count = word(strings, 0) as usize;
        let start = word(strings, 4 + reference as usize * 4) as usize;
        let end = word(strings, 8 + reference as usize * 4) as usize;
        std::str::from_utf8(&strings[4 + (count + 1) * 4 + start..4 + (count + 1) * 4 + end])
            .unwrap()
    }

    #[test]
    fn settings_follow_symbols_after_reorder_and_retain_delisted_and_missing_markets() {
        let mut store = Store::default();
        store.set_markets(vec![market("A"), market("B")]);
        store.set_settings([
            (
                0,
                MarketSetting {
                    leverage: 5.,
                    ..MarketSetting::default()
                },
            ),
            (
                1,
                MarketSetting {
                    leverage: 9.,
                    ..MarketSetting::default()
                },
            ),
            (
                100,
                MarketSetting {
                    leverage: 100.,
                    ..MarketSetting::default()
                },
            ),
        ]);
        store.update_setting("ORPHAN", |setting| setting.leverage = 11.);
        store.take_pending();
        store.set_markets(vec![market("B"), market("A")]);
        assert_eq!(store.setting("A").unwrap().leverage, 5.);
        assert_eq!(store.setting("B").unwrap().leverage, 9.);
        let pending = store.take_pending();
        assert!(pending.changes.settings);
        let mut writer = FrameWriter::new(Vec::new(), 1.);
        store.write(&pending, &mut writer);
        let frame = writer.finish();
        let settings = wire::sections(&frame)
            .find(|(kind, _)| *kind == section::SETTINGS)
            .unwrap()
            .1;
        assert_eq!(word(settings, 0), 3, "invalid index cannot invent a symbol");
        assert_eq!(
            (word(settings, 4), word(settings, 8), word(settings, 12)),
            (0, 1, wire::NONE)
        );
        // Three rows: 32 bytes of indices/enums, then three f64 columns.
        assert_eq!(frame_string(&frame, word(settings, 104)), "B");
        assert_eq!(frame_string(&frame, word(settings, 108)), "A");
        assert_eq!(frame_string(&frame, word(settings, 112)), "ORPHAN");
        store.set_markets(vec![market("B")]);
        assert_eq!(store.setting("A").unwrap().leverage, 5.);
        assert_eq!(store.setting("ORPHAN").unwrap().leverage, 11.);
        store.set_markets(vec![market("A"), market("B"), market("ORPHAN")]);
        assert_eq!(store.setting("A").unwrap().leverage, 5.);
        assert_eq!(store.setting("ORPHAN").unwrap().leverage, 11.);
    }

    #[test]
    fn pretty_symbols_preserve_native_empty_and_absent_values() {
        let mut store = Store::default();
        let mut native = market("A");
        native.pretty_symbol = Some("Native / 株式".into());
        let mut empty = market("B");
        empty.pretty_symbol = Some(String::new());
        store.set_markets(vec![native, empty, market("C")]);
        let mut writer = FrameWriter::new(Vec::new(), 1.);
        store.write_markets(&mut writer);
        let frame = writer.finish();
        assert_eq!(u16::from_le_bytes(frame[18..20].try_into().unwrap()), 1);
        let rows = wire::sections(&frame).next().unwrap().1;
        // Three rows: 64 aligned bytes of identity/flags and ten f64 columns.
        assert_eq!(frame_string(&frame, word(rows, 304)), "Native / 株式");
        assert_eq!(frame_string(&frame, word(rows, 308)), "");
        assert_eq!(word(rows, 312), wire::NONE);
    }

    #[test]
    fn orphan_positions_retain_both_exact_id_and_symbol() {
        let mut store = market_position_store();
        store.positions[0].symbol = "DELISTED".into();
        store.positions[0].id = "venue-position-7".into();
        let mut writer = FrameWriter::new(Vec::new(), 1.);
        store.write_positions(&mut writer);
        let frame = writer.finish();
        assert_eq!(u16::from_le_bytes(frame[18..20].try_into().unwrap()), 2);
        let rows = wire::sections(&frame).next().unwrap().1;
        assert_eq!(word(rows, 4), wire::NONE);
        assert_eq!(frame_string(&frame, word(rows, 104)), "venue-position-7");
        assert_eq!(frame_string(&frame, word(rows, 108)), "DELISTED");
    }

    #[test]
    fn mid_price_replacement_and_sparse_changes_preserve_absence_and_clear_values() {
        let mut store = Store::default();
        store.set_tickers(vec![Ticker {
            mid_price: Some(100.5),
            ..ticker("ORPHAN")
        }]);
        let mut writer = FrameWriter::new(Vec::new(), 1.);
        store.write_tickers(&mut writer);
        let frame = writer.finish();
        assert_eq!(u16::from_le_bytes(frame[18..20].try_into().unwrap()), 1);
        let rows = wire::sections(&frame).next().unwrap().1;
        assert_eq!(f64::from_le_bytes(rows[96..104].try_into().unwrap()), 100.5);
        assert_eq!(frame_string(&frame, word(rows, 104)), "ORPHAN");
        store.take_pending();
        for value in [Some(101.5), None] {
            store.update_ticker("ORPHAN", |ticker| ticker.mid_price = value);
            let pending = store.take_pending();
            assert_eq!(pending.ticker_deltas, [(0, 1 << 11)]);
            let mut writer = FrameWriter::new(Vec::new(), 2.);
            store.write(&pending, &mut writer);
            let frame = writer.finish();
            assert_eq!(u16::from_le_bytes(frame[18..20].try_into().unwrap()), 1);
            let rows = wire::sections(&frame).next().unwrap().1;
            let encoded = f64::from_le_bytes(rows[16..24].try_into().unwrap());
            assert!(value.map_or(encoded.is_nan(), |value| encoded == value));
        }
        store.update_ticker("ORPHAN", |ticker| ticker.mid_price = None);
        assert!(store.take_pending().ticker_deltas.is_empty());
    }

    fn ticker(symbol: &str) -> Ticker {
        Ticker {
            id: symbol.into(),
            symbol: symbol.into(),
            ..Ticker::default()
        }
    }

    #[test]
    fn live_ticker_after_the_seed_never_creates_a_row_the_seed_omitted() {
        let mut store = Store::default();
        store.set_markets(vec![market("AAA"), market("DELISTED")]);
        store.set_tickers(vec![ticker("AAA")]);
        store.update_ticker("DELISTED", |ticker| ticker.mark = 0.15);
        assert!(store.ticker("DELISTED").is_none());
        store.update_ticker("AAA", |ticker| ticker.mark = 2.0);
        assert_eq!(store.ticker("AAA").unwrap().mark, 2.0);
        // Test markets share the base "LIVE".
        store.want_ticker_for_base("LIVE");
        store.update_ticker("DELISTED", |ticker| ticker.mark = 0.15);
        assert_eq!(store.ticker("DELISTED").unwrap().mark, 0.15);
    }

    #[test]
    fn live_ticker_recovers_a_skipped_seed_row_without_claiming_seed_success() {
        let mut store = Store::default();
        store.set_markets(vec![market("BBB"), market("AAA")]);
        assert!(!store.loaded().tickers);
        store.update_ticker("BBB", |ticker| ticker.last = 12.0);
        assert!(!store.loaded().tickers);
        assert_eq!(store.ticker("BBB").unwrap().last, 12.0);
        assert!(store.changes.tickers_replaced);
        let index = store.ensure_ticker("BBB").unwrap();
        assert_eq!(index, store.ensure_ticker("BBB").unwrap());
        store.update_ticker("AAA", |ticker| ticker.bid = 11.0);
        assert_eq!(store.ticker("AAA").unwrap().bid, 11.0);
        assert_eq!(store.ticker("BBB").unwrap().last, 12.0);
        store.update_ticker("UNKNOWN", |ticker| ticker.last = 100.0);
        assert!(store.ticker("UNKNOWN").is_none());
        assert_eq!(store.tickers().len(), 2);
    }

    #[test]
    fn an_empty_catalogue_is_never_applied() {
        let mut store = Store::default();
        store.set_markets(Vec::new());
        assert!(
            !store.loaded().markets,
            "an empty first answer leaves markets unloaded"
        );
        assert!(store.take_rejected_empty_catalogue());
        assert!(
            !store.take_rejected_empty_catalogue(),
            "each rejection is reported once"
        );
        store.set_markets(vec![market("AAA")]);
        store.set_markets(Vec::new());
        assert_eq!(
            store.markets().len(),
            1,
            "an empty refresh keeps the previous catalogue"
        );
        assert!(store.market("AAA").is_some());
        assert!(store.loaded().markets);
        assert!(store.take_rejected_empty_catalogue());
    }

    fn market(symbol: &str) -> Market {
        Market {
            id: symbol.into(),
            symbol: symbol.into(),
            pretty_symbol: None,
            base: "LIVE".into(),
            quote: "USDT".into(),
            active: true,
            precision: crate::model::Precision {
                amount: 0.001,
                price: 0.01,
            },
            limits: crate::model::Limits {
                amount: crate::model::MinMax {
                    min: 0.001,
                    max: 1000.0,
                },
                leverage: crate::model::MinMax {
                    min: 1.0,
                    max: 100.0,
                },
                price: None,
            },
            contract_size: Some(1.0),
            is_expiring: None,
            is_inverse: None,
            is_spot: None,
            is_perpetual: None,
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }
    }

    #[test]
    fn ticker_identity_tail_preserves_orphans_and_leaves_legacy_columns_unchanged() {
        let mut store = Store::default();
        store.set_markets(vec![market("LIVEUSDT")]);
        store.set_tickers(vec![ticker("LIVEUSDT")]);
        let mut writer = FrameWriter::new(vec![], 0.0);
        store.write_tickers(&mut writer);
        let legacy = writer.finish();
        let (_, legacy_payload) = crate::wire::sections(&legacy)
            .find(|(kind, _)| *kind == section::TICKERS)
            .unwrap();
        assert_eq!(
            legacy_payload.len(),
            96,
            "known markets retain the old ticker layout"
        );

        let mut orphan = ticker("OLDUSDT");
        orphan.id = "native-retired-id".into();
        orphan.last = 42.0;
        store.set_tickers(vec![ticker("LIVEUSDT"), orphan]);
        let mut writer = FrameWriter::new(vec![], 0.0);
        store.write_tickers(&mut writer);
        let frame = writer.finish();
        let (_, payload) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::TICKERS)
            .unwrap();
        let word = |at| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
        assert_eq!(payload.len(), 208);
        assert_eq!((word(0), word(4), word(8)), (2, 0, wire::NONE));
        assert_eq!(
            f64::from_le_bytes(payload[56..64].try_into().unwrap()),
            42.0
        );
        assert_eq!((word(192), word(196), word(200), word(204)), (0, 1, 0, 2));
        let (_, strings) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::STRINGS)
            .unwrap();
        assert_eq!(u32::from_le_bytes(strings[..4].try_into().unwrap()), 3);
        let expected = b"LIVEUSDTOLDUSDTnative-retired-id";
        assert_eq!(&strings[20..20 + expected.len()], expected);
        assert_eq!(
            store.markets().len(),
            1,
            "ticker identity does not synthesize markets"
        );
    }

    #[test]
    fn orphan_ticker_deltas_keep_the_existing_row_index_and_packed_shape() {
        let mut store = Store::default();
        store.set_markets(vec![market("LIVEUSDT")]);
        store.set_tickers(vec![ticker("LIVEUSDT"), ticker("OLDUSDT")]);
        store.take_pending();
        store.update_ticker("OLDUSDT", |ticker| ticker.last = 42.0);
        let pending = store.take_pending();
        assert_eq!(pending.ticker_deltas, [(1, 1 << 2)]);
        let mut writer = FrameWriter::new(vec![], 0.0);
        store.write(&pending, &mut writer);
        let frame = writer.finish();
        let (_, payload) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::TICKER_DELTAS)
            .unwrap();
        assert_eq!(payload.len(), 24);
        let values = payload
            .as_chunks::<8>()
            .0
            .iter()
            .map(|bytes| f64::from_le_bytes(*bytes))
            .collect::<Vec<_>>();
        assert_eq!(values, [1.0, 4.0, 42.0]);
    }

    #[test]
    fn ticker_lookup_tracks_unsorted_replacements_and_last_duplicate() {
        let mut store = Store::default();
        let mut duplicate = ticker("A");
        duplicate.last = 9.;
        store.set_tickers(vec![ticker("C"), ticker("A"), ticker("B"), duplicate]);
        assert_eq!(store.ticker("A").unwrap().last, 9.);
        store.update_ticker("B", |row| row.last = 5.);
        assert_eq!(store.tickers()[2].last, 5.);
        assert!(store.ticker("missing").is_none());
        store.set_tickers(vec![ticker("B")]);
        assert!(store.ticker("A").is_none());
        assert_eq!(store.ticker("B").unwrap().last, 0.);
    }

    #[test]
    fn ticker_lookup_replacement_recovery_and_duplicate_deltas_stay_coherent() {
        let mut store = Store::default();
        store.set_markets(vec![market("A"), market("B"), market("C")]);
        for _ in 0..3 {
            let mut winner = ticker("A");
            winner.last = 9.;
            store.set_tickers(vec![ticker("C"), ticker("A"), ticker("B"), winner]);
            store.take_pending();
            store.update_ticker("A", |row| row.last = -0.);
            assert_eq!(store.tickers()[1].last.to_bits(), 0f64.to_bits());
            assert_eq!(store.tickers()[3].last.to_bits(), (-0f64).to_bits());
            assert_eq!(store.take_pending().ticker_deltas, [(3, 1 << 2)]);
            assert_eq!(store.ensure_ticker("A"), Some(3));
            assert_eq!(store.tickers().len(), 4);
            store.set_tickers(vec![ticker("B")]);
            assert!(store.ticker("A").is_none());
            assert!(store.ticker("C").is_none());
            assert_eq!(store.ensure_ticker("A"), Some(1));
            assert_eq!(store.ensure_ticker("A"), Some(1));
            assert_eq!(
                store
                    .tickers()
                    .iter()
                    .map(|r| r.symbol.as_str())
                    .collect::<Vec<_>>(),
                ["B", "A"]
            );
            assert_eq!(store.ensure_ticker("unknown"), None);
            store.set_tickers(Vec::new());
            assert!(store.ticker("B").is_none());
            assert!(store.ticker("A").is_none());
            assert_eq!(store.ensure_ticker("C"), Some(0));
            assert_eq!(store.ticker("C").unwrap().symbol, "C");
        }
    }

    #[test]
    fn installed_catalogue_tables_release_parser_growth_capacity() {
        let mut store = Store::default();
        let mut markets = Vec::with_capacity(1024);
        let mut tickers = Vec::with_capacity(1024);
        for index in 0..750 {
            let symbol = format!("ROW{index}");
            markets.push(market(&symbol));
            tickers.push(ticker(&symbol));
        }
        store.set_markets(markets);
        store.set_tickers(tickers);
        assert_eq!(
            (store.markets.capacity(), store.tickers.capacity()),
            (750, 750)
        );
        assert!(store.market("ROW749").is_some());
        assert!(store.ticker("ROW749").is_some());

        // Compaction must still allow live recovery of an omitted seed ticker.
        store.set_tickers(vec![ticker("ROW0")]);
        assert_eq!(store.ensure_ticker("ROW749"), Some(1));
        assert_eq!(store.ticker("ROW749").unwrap().id, "ROW749");
    }

    #[test]
    fn replacing_a_large_ticker_table_releases_obsolete_index_capacity() {
        let mut store = Store::default();
        for _ in 0..3 {
            store.set_tickers((0..4096).map(|i| ticker(&format!("ROW{i}"))).collect());
            let large = store.ticker_by_symbol.capacity();
            assert!(store.ticker("ROW4095").is_some());
            store.set_tickers(vec![ticker("small")]);
            assert!(store.ticker("ROW4095").is_none());
            assert!(store.ticker_by_symbol.capacity() < large);
            store.set_tickers(Vec::new());
            assert!(store.ticker("small").is_none());
            assert_eq!(store.ticker_by_symbol.capacity(), 0);
        }
    }

    #[test]
    fn indexed_updates_match_symbol_updates_and_ignore_missing_rows() {
        let mut by_symbol = Store::default();
        let mut by_index = Store::default();
        for store in [&mut by_symbol, &mut by_index] {
            store.set_tickers(vec![ticker("C"), ticker("A"), ticker("B")]);
            store.take_pending();
        }
        by_symbol.update_ticker("A", |row| {
            row.last = 7.;
            row.volume = 3.;
        });
        by_index.update_ticker_at(1, |row| {
            row.last = 7.;
            row.volume = 3.;
        });
        by_index.update_ticker_at(u32::MAX, |_| panic!("invalid row reached closure"));
        assert_eq!(
            by_symbol.take_pending().ticker_deltas,
            by_index.take_pending().ticker_deltas
        );
        assert_eq!(by_index.tickers()[1].last, 7.);
    }

    fn receipts(store: &mut Store) -> Vec<(u32, bool)> {
        store.take_pending().ticker_receipts
    }

    #[test]
    fn ticker_receipts_count_deliveries_and_never_kept_or_display_rows() {
        let mut store = Store::default();
        store.set_tickers(vec![priced("A", 1., 1.), priced("B", 1., 1.)]);
        store.update_ticker("A", |row| row.last = 2.);
        assert!(receipts(&mut store).is_empty(), "nobody asked");

        store.set_ticker_receipts(vec!["B".into(), "GONE".into()]);
        store.update_ticker("A", |row| row.last = 3.);
        assert!(receipts(&mut store).is_empty(), "A is not watched");
        store.update_ticker("B", |_| {});
        assert_eq!(receipts(&mut store), [(1, false)], "an equal row arrived");
        assert!(receipts(&mut store).is_empty(), "each frame starts over");
        store.update_ticker("B", |row| row.mark = 4.);
        store.observe_ticker_fields("B", 1 << 2);
        store.update_ticker("B", |row| row.bid = 4.);
        assert_eq!(receipts(&mut store), [(1, true)]);

        store.show_ticker(priced("B", 9., 9.));
        assert!(
            receipts(&mut store).is_empty(),
            "a display read is no delivery"
        );
        store.read_ticker(priced("B", 7., 9.));
        assert!(
            receipts(&mut store).is_empty(),
            "nor is a price one order asked for"
        );
        store.set_tickers(vec![priced("B", 8., 9.), priced("A", 3., 1.)]);
        assert!(receipts(&mut store).is_empty(), "a replaced table is none");
        store.update_ticker("B", |row| row.last = 5.);
        store.set_ticker_receipts(vec!["B".into(), "A".into()]);
        store.set_tickers(vec![priced("A", 3., 1.), priced("B", 5., 9.)]);
        assert_eq!(receipts(&mut store), [(1, true)], "kept by symbol, not row");
        store.set_ticker_receipts(vec![]);
        store.update_ticker("B", |row| row.last = 6.);
        assert!(receipts(&mut store).is_empty());
    }

    #[test]
    fn a_receipt_alone_makes_a_frame_and_a_zero_last_is_no_trade() {
        let mut store = Store::default();
        store.set_tickers(vec![priced("A", 1., 1.), priced("B", 0., 1.)]);
        store.take_pending();
        store.set_ticker_receipts(vec!["A".into(), "B".into()]);
        store.update_ticker("B", |_| {});
        store.observe_ticker_fields("A", 1 << 2);
        let pending = store.take_pending();
        let mut writer = FrameWriter::new(vec![], 0.);
        store.write(&pending, &mut writer);
        assert!(writer.is_empty());
        store.write_ticker_receipts(&pending, &mut writer, |_| true);
        assert!(!writer.is_empty());
        let frame = writer.finish();
        let rows: Vec<u32> = crate::wire::sections(&frame)
            .filter(|(kind, _)| *kind == section::TICKER_RECEIPTS)
            .flat_map(|(_, bytes)| bytes.as_chunks::<4>().0)
            .map(|word| u32::from_le_bytes(*word))
            .collect();
        assert_eq!(rows, [0, 3, 1, 0]);
    }

    #[test]
    fn indexed_observed_updates_preserve_reference_times_and_exact_delta_frames() {
        for export_observations in [false, true] {
            let mut separate = Store::default();
            let mut combined = Store::default();
            for store in [&mut separate, &mut combined] {
                store.export_ticker_observations = export_observations;
                store.set_tickers(vec![ticker("B"), ticker("A"), ticker("A")]);
                store.take_pending();
            }
            // Includes an unchanged observation, a changed value, signed zero,
            // omitted references, and a message with no reference observation.
            for (now, observed, last, mark) in [
                (1., 1 << 2, 0., 0.),
                (2., 1 << 3, 0., 5.),
                (3., (1 << 2) | (1 << 4), -0., 5.),
                (4., 0, -0., 5.),
                (5., 1, -0., 5.),
            ] {
                separate.set_clock(now);
                combined.set_clock(now);
                let update = |row: &mut Ticker| {
                    row.last = last;
                    row.mark = mark;
                };
                separate.update_ticker("A", update);
                separate.observe_ticker_fields("A", observed);
                combined.update_ticker_at_observed(2, observed, update);
                assert_eq!(combined.ticker_seen_at, separate.ticker_seen_at);
                assert_eq!(combined.ticker_observed_at, separate.ticker_observed_at);
                assert_eq!(combined.ticker_revision, separate.ticker_revision);
                assert_eq!(combined.tickers()[1].last.to_bits(), 0f64.to_bits());
                let separate_pending = separate.take_pending();
                let combined_pending = combined.take_pending();
                assert_eq!(
                    combined_pending.ticker_deltas,
                    separate_pending.ticker_deltas
                );
                let mut separate_frame = FrameWriter::new(vec![], now);
                let mut combined_frame = FrameWriter::new(vec![], now);
                separate.write(&separate_pending, &mut separate_frame);
                combined.write(&combined_pending, &mut combined_frame);
                assert_eq!(combined_frame.finish(), separate_frame.finish());
            }
            let times = combined.ticker_observed_at.clone();
            combined.update_ticker_at_observed(u32::MAX, u16::MAX, |_| {
                panic!("invalid ticker index reached closure")
            });
            assert_eq!(combined.ticker_observed_at, times);
            assert!(combined.take_pending().ticker_deltas.is_empty());
        }
    }

    fn priced(symbol: &str, last: f64, mark: f64) -> Ticker {
        Ticker {
            last,
            mark,
            index: mark,
            ..ticker(symbol)
        }
    }

    fn mark_fresh_at(store: &Store, symbol: &str, now: f64) -> Option<f64> {
        crate::protective_amend::fresh_reference(store, symbol, StopTriggerType::MarkPrice, now)
    }

    #[test]
    fn rediscovery_does_not_refresh_a_surviving_stale_mark() {
        let mut store = Store::default();
        store.set_clock(1_000.);
        store.set_tickers(vec![priced("BTC", 99., 100.)]);
        store.set_clock(20_000.);
        let mut carried = store.tickers().to_vec();
        carried.push(priced("ETH", 9., 10.));
        store.set_tickers(carried);
        for reference in [
            StopTriggerType::LastPrice,
            StopTriggerType::MarkPrice,
            StopTriggerType::IndexPrice,
        ] {
            assert_eq!(store.reference_seen_at("BTC", reference), Some(1_000.));
            assert_eq!(store.reference_seen_at("ETH", reference), Some(20_000.));
        }
        assert_eq!(store.ticker_observed_at[0], [1_000.; 3]);
        assert_eq!(store.ticker_observed_at[1], [20_000.; 3]);
        assert_eq!(store.ticker("BTC").unwrap().mark, 100.);
        assert!(
            mark_fresh_at(&store, "BTC", 20_000.).is_none(),
            "a carried 19 s old mark must not pass the protective freshness gate"
        );
        assert_eq!(mark_fresh_at(&store, "ETH", 20_000.), Some(10.));
    }

    #[test]
    fn replacement_stamps_only_the_references_whose_value_changed() {
        let mut store = Store::default();
        store.set_clock(1_000.);
        store.set_tickers(vec![priced("BTC", 99., 100.)]);
        store.set_clock(20_000.);
        store.set_tickers(vec![Ticker {
            mark: 101.,
            ..priced("BTC", 99., 100.)
        }]);
        assert_eq!(
            store.reference_seen_at("BTC", StopTriggerType::LastPrice),
            Some(1_000.)
        );
        assert_eq!(
            store.reference_seen_at("BTC", StopTriggerType::MarkPrice),
            Some(20_000.)
        );
        assert_eq!(store.ticker_observed_at[0], [1_000., 20_000., 1_000.]);
        assert_eq!(mark_fresh_at(&store, "BTC", 20_000.), Some(101.));
    }

    #[test]
    fn a_streamed_mark_after_rediscovery_still_freshens_it() {
        let mut store = Store::default();
        store.set_clock(1_000.);
        store.set_tickers(vec![priced("BTC", 99., 100.)]);
        store.set_clock(20_000.);
        store.set_tickers(store.tickers().to_vec());
        store.set_clock(21_000.);
        store.update_ticker("BTC", |ticker| ticker.mark = 102.);
        assert_eq!(
            store.reference_seen_at("BTC", StopTriggerType::MarkPrice),
            Some(21_000.)
        );
        assert_eq!(mark_fresh_at(&store, "BTC", 21_000.), Some(102.));
        store.set_clock(22_000.);
        store.observe_ticker_fields("BTC", 1 << 3);
        assert_eq!(
            store.reference_seen_at("BTC", StopTriggerType::MarkPrice),
            Some(22_000.),
            "an explicitly reported unchanged mark still counts as observed"
        );
    }

    #[test]
    fn rediscovery_keeps_an_on_demand_mark_and_its_receipt_time() {
        let mut store = Store::default();
        store.set_clock(1_000.);
        store.set_tickers(vec![priced("BTC", 99., 100.)]);
        // The on-demand read answers with the venue's current mark.
        store.set_clock(15_000.);
        store.update_ticker("BTC", |ticker| ticker.mark = 103.);
        store.observe_ticker_fields("BTC", 1 << 3);
        store.set_clock(18_000.);
        store.set_tickers(store.tickers().to_vec());
        assert_eq!(store.ticker("BTC").unwrap().mark, 103.);
        assert_eq!(
            store.reference_seen_at("BTC", StopTriggerType::MarkPrice),
            Some(15_000.)
        );
        assert_eq!(mark_fresh_at(&store, "BTC", 18_000.), Some(103.));
        assert!(mark_fresh_at(&store, "BTC", 20_001.).is_none());
    }

    /// TEAL-1577: dated by the engine's receipt, not by when a row was carried over or shown.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_quote_is_dated_by_its_own_report() {
        let mut store = Store::default();
        store.set_clock(1_000.);
        store.set_tickers(vec![priced("BTC", 99., 100.)]);
        store.set_clock(20_000.);
        store.set_tickers(store.tickers().to_vec());
        assert_eq!(
            store.quoted_at("BTC"),
            Some(1_000.),
            "carried over, not new"
        );
        store.update_ticker("BTC", |ticker| ticker.mark = 102.);
        store.observe_ticker_fields("BTC", 1 << 3);
        assert_eq!(store.quoted_at("BTC"), Some(1_000.), "a mark is no quote");
        store.update_ticker("BTC", |ticker| ticker.last = 98.);
        assert_eq!(store.quoted_at("BTC"), Some(20_000.));
        store.set_clock(30_000.);
        let row = store.ticker("BTC").unwrap().clone();
        store.read_ticker(row.clone());
        assert_eq!(
            store.quoted_at("BTC"),
            Some(30_000.),
            "asked for and answered"
        );
        store.show_ticker(row);
        assert_eq!(store.quoted_at("BTC"), Some(f64::NEG_INFINITY));
        assert_eq!(store.quoted_at("ETH"), None);
    }

    /// A connection takes only its own prices with it, and they never come back by waiting.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_coin_of_a_connection_that_stays_up_keeps_its_price_when_another_ends() {
        let (one, two) = (crate::SocketId(1), crate::SocketId(2));
        let mut store = Store::default();
        store.set_clock(1_000.);
        store.set_tickers(["A", "B", "READ"].map(|s| priced(s, 99., 100.)).to_vec());
        for (socket, symbol) in [(one, "A"), (two, "B")] {
            store.quotes_come_from(QuoteSource::Socket(socket));
            store.update_ticker(symbol, |ticker| ticker.last = 101.);
        }
        // A read says nothing of which connection keeps the coin current.
        store.quotes_come_from(QuoteSource::Read);
        store.update_ticker("B", |ticker| ticker.last = 102.);
        let (mark, news) = (store.read_mark(), store.quote_news());
        store.quotes_ended(one);
        assert_eq!(
            store.tickers_since(Some(mark)).1.len(),
            2,
            "the algos learn it"
        );
        assert!(store.quote_news() > news);
        store.set_clock(1e9);
        let waits = |store: &Store| ["A", "B", "READ"].map(|symbol| store.awaits_quote(symbol));
        assert_eq!(waits(&store), [true, false, true]);
        store.quotes_come_from(QuoteSource::Socket(crate::SocketId(3)));
        store.update_ticker("A", |ticker| ticker.last = 101.);
        store.quotes_ended(one);
        assert_eq!(
            waits(&store),
            [false, false, true],
            "its new connection is up"
        );
        store.quotes_ended(two);
        assert_eq!(waits(&store), [false, true, true]);
    }

    /// What a connection still brings after it ended is shown, and makes no coin current.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_late_price_of_an_ended_connection_is_not_current() {
        let (one, two) = (crate::SocketId(1), crate::SocketId(2));
        let mut store = Store::default();
        store.set_clock(1_000.);
        store.quotes_come_from(QuoteSource::Socket(one));
        store.set_tickers(vec![priced("A", 99., 100.), priced("B", 99., 100.)]);
        store.quotes_come_from(QuoteSource::Socket(two));
        store.update_ticker("B", |ticker| ticker.last = 101.);
        store.quotes_ended(one);
        store.quotes_come_from(QuoteSource::Ended);
        let waits = |store: &Store| ["A", "B"].map(|symbol| store.awaits_quote(symbol));
        store.update_ticker("A", |ticker| ticker.last = ticker.last.max(0.));
        store.observe_ticker_fields("A", 0b111);
        store.update_ticker("A", |ticker| ticker.last = 98.);
        assert_eq!(store.ticker("A").unwrap().last, 98.);
        assert_eq!(waits(&store), [true, false]);
        store.update_ticker("B", |ticker| ticker.last = 97.);
        assert_eq!(
            waits(&store),
            [true, true],
            "its price is the ended one's now"
        );
        store.set_tickers(vec![priced("A", 1., 2.), priced("B", 1., 2.)]);
        assert_eq!(waits(&store), [true, true]);
        store.quotes_come_from(QuoteSource::Socket(two));
        store.update_ticker("A", |ticker| ticker.last = 99.);
        assert_eq!(waits(&store), [false, true]);
    }

    /// Zero stands for no price, whoever writes it.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_price_of_zero_is_not_heard() {
        let one = crate::SocketId(1);
        let mut store = Store::default();
        store.set_clock(1_000.);
        let none = Ticker {
            mark: 100.,
            ..ticker("NONE")
        };
        store.set_tickers(vec![none, priced("A", 99., 100.)]);
        assert!(store.awaits_quote("NONE"), "a mark alone is no quote");
        store.quotes_come_from(QuoteSource::Socket(one));
        store.quotes_ended(one);
        store.update_ticker("A", |ticker| ticker.bid = 0.);
        store.update_ticker("A", |ticker| ticker.bid = 0.);
        store.observe_ticker_fields("A", 0b1);
        assert!(store.awaits_quote("A"), "an empty side");
        store.update_ticker("A", |ticker| ticker.ask = 101.);
        assert!(!store.awaits_quote("A"));
        store.update_ticker("A", |ticker| ticker.bid = 98.);
        store.update_ticker("A", |ticker| ticker.bid = 0.);
        assert!(!store.awaits_quote("A"), "the other side stands");
        store.update_ticker("A", |ticker| {
            (ticker.bid, ticker.ask, ticker.last) = (0., 0., 0.);
        });
        assert!(store.awaits_quote("A"), "nothing is left");
    }

    /// TEAL-1578: after a price connection ended, each coin is heard by its own price, also an
    /// unchanged one, and looked at only until then.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_unchanged_price_counts_once_for_its_own_coin_after_a_connection_ended() {
        let mut store = Store::default();
        store.set_clock(1_000.);
        store.set_tickers(vec![priced("BTC", 99., 100.), priced("ETH", 9., 10.)]);
        let (btc, eth) = (
            store.ticker("BTC").unwrap().clone(),
            store.ticker("ETH").unwrap().clone(),
        );
        for now in [2_000., 3_000.] {
            store.set_clock(now);
            store.update_ticker("BTC", |ticker| ticker.last = btc.last);
            store.observe_ticker_fields("BTC", 1 << 2);
        }
        assert_eq!(
            store.quote_passes(),
            0,
            "none while no connection has ended"
        );
        assert_eq!(store.quoted_at("BTC"), Some(1_000.));

        store.quotes_ended(crate::SocketId(1));
        store.set_clock(4_000.);
        store.take_pending();
        // None of these brings a price: a mark, a price kept as it was, a row that may be older.
        store.update_ticker("BTC", |ticker| ticker.mark = btc.mark);
        store.update_ticker("BTC", |ticker| ticker.bid = ticker.bid.max(0.));
        store.carry_ticker("BTC", |ticker| ticker.last = btc.last);
        assert!(store.awaits_quote("BTC"), "not judged is not heard");
        assert_eq!(store.quote_passes(), 2);

        let mark = store.read_mark();
        store.update_ticker("BTC", |ticker| ticker.last = btc.last);
        assert_eq!(store.quoted_at("BTC"), Some(4_000.));
        assert!(store.awaits_quote("ETH"), "another coin is not heard");
        assert_eq!(
            store.tickers_since(Some(mark)).1.len(),
            1,
            "the algos learn it"
        );
        assert!(
            store.take_pending().ticker_deltas.is_empty(),
            "the page does not"
        );
        store.update_ticker("ETH", |ticker| ticker.last = eth.last);

        let (passes, mark) = (store.quote_passes(), store.read_mark());
        store.set_clock(60_000.);
        for _ in 0..1_000 {
            store.update_ticker("BTC", |ticker| ticker.last = btc.last);
            store.update_ticker("ETH", |ticker| ticker.mark = eth.mark);
            store.observe_ticker_fields("ETH", 1 << 2);
        }
        assert_eq!(store.quote_passes(), passes, "every coin was heard");
        assert!(store.tickers_since(Some(mark)).1.is_empty());
    }

    #[test]
    fn drains_only_changed_ticker_fields_after_the_initial_list() {
        let mut store = Store::default();
        store.set_tickers(vec![ticker("A"), ticker("B"), ticker("C")]);
        store.update_ticker("A", |t| t.bid = 5.0);
        let first = store.take_pending();
        assert!(first.changes.tickers_replaced);
        assert!(
            first.ticker_deltas.is_empty(),
            "full list supersedes deltas"
        );

        store.update_ticker("B", |t| t.last = 1.0);
        store.update_ticker("B", |t| {
            t.last = 2.0;
            t.volume = 7.0;
        });
        store.update_ticker("C", |t| t.last = 0.0);
        let second = store.take_pending();
        assert!(!second.changes.tickers_replaced);
        assert_eq!(second.ticker_deltas, [(1, (1 << 2) | (1 << 9))]);
        assert!(store.take_pending().ticker_deltas.is_empty());
    }

    #[test]
    fn scalar_settings_retain_the_original_scalar_offset_with_fixed_revision_one_tails() {
        let mut store = Store::default();
        store.set_markets(vec![market("A")]);
        store.set_settings([(
            0,
            MarketSetting {
                leverage: 15.0,
                margin_type: Some(MarginType::Cross),
                ..MarketSetting::default()
            },
        )]);
        let mut writer = FrameWriter::new(vec![], 0.0);
        store.write_settings(&mut writer);
        let frame = writer.finish();
        let (_, payload) = crate::wire::sections(&frame).next().unwrap();
        assert_eq!(u16::from_le_bytes(frame[18..20].try_into().unwrap()), 1);
        assert_eq!(payload.len(), 48);
        assert_eq!(
            f64::from_le_bytes(payload[16..24].try_into().unwrap()),
            15.0
        );
        for offset in [24, 32] {
            assert_eq!(
                f64::from_le_bytes(payload[offset..offset + 8].try_into().unwrap()),
                15.0
            );
        }
        assert_eq!(frame_string(&frame, word(payload, 40)), "A");
    }

    #[test]
    fn settings_append_independent_leverages_after_the_original_scalar_column() {
        let mut store = Store::default();
        store.set_markets(vec![market("A"), market("B")]);
        store.set_settings([
            (
                0,
                MarketSetting {
                    leverage: 20.0,
                    margin_type: Some(MarginType::Cross),
                    buy_leverage: Some(20.0),
                    sell_leverage: Some(30.0),
                },
            ),
            (
                1,
                MarketSetting {
                    leverage: 15.0,
                    ..MarketSetting::default()
                },
            ),
        ]);
        let mut writer = FrameWriter::new(vec![], 0.0);
        store.write_settings(&mut writer);
        let frame = writer.finish();
        let (_, payload) = crate::wire::sections(&frame).next().unwrap();
        let value = |offset| f64::from_le_bytes(payload[offset..offset + 8].try_into().unwrap());
        assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()), 2);
        assert_eq!((value(24), value(32)), (20.0, 15.0));
        assert_eq!((value(40), value(56)), (20.0, 30.0));
        assert_eq!((value(48), value(64)), (15.0, 15.0));
    }

    fn balance_frame(store: &mut Store) -> Vec<u8> {
        let pending = store.take_pending();
        let mut writer = FrameWriter::new(vec![], 0.0);
        store.write(&pending, &mut writer);
        writer.finish()
    }

    #[test]
    fn market_flags_carry_the_venue_quantity_units() {
        let mut store = Store::default();
        store.set_quantity_units(crate::QuantityUnits::ContractCount);
        store.set_markets(vec![market("A"), market("B")]);
        let frame = balance_frame(&mut store);
        let (_, markets) = wire::sections(&frame)
            .find(|(kind, _)| *kind == section::MARKETS)
            .unwrap();
        let flags = &markets[4 + 2 * 16..4 + 2 * 16 + 8];
        for flag in flags.chunks(4) {
            let flag = u32::from_le_bytes(flag.try_into().unwrap());
            assert_eq!(flag >> market_flag::UNITS_SHIFT & 0xf, 3);
            assert_eq!(flag & market_flag::ACTIVE, market_flag::ACTIVE);
        }
    }

    #[test]
    fn market_flags_carry_reduce_only_market_independently_of_spot_and_quantity_units() {
        let mut store = Store::default();
        store.set_quantity_units(crate::QuantityUnits::ContractCount);
        store.set_markets(vec![
            market("unknown"),
            Market {
                reduce_only_market: true,
                ..market("perp")
            },
        ]);
        let frame = balance_frame(&mut store);
        let (_, rows) = wire::sections(&frame)
            .find(|(kind, _)| *kind == section::MARKETS)
            .unwrap();
        let flags: Vec<_> = rows[36..44]
            .chunks(4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        assert_eq!(flags[0] & market_flag::REDUCE_ONLY_MARKET, 0);
        assert_eq!(
            flags[1] & market_flag::REDUCE_ONLY_MARKET,
            market_flag::REDUCE_ONLY_MARKET
        );
        assert!(
            flags
                .iter()
                .all(|flags| flags >> market_flag::UNITS_SHIFT & 0xf == 3)
        );
    }

    #[test]
    fn market_flags_carry_isolated_only_only_when_set_true() {
        let mut store = Store::default();
        let rows: Vec<_> = [None, Some(false), Some(true)]
            .into_iter()
            .zip(["A", "B", "C"])
            .map(|(isolated_only, symbol)| Market {
                isolated_only,
                ..market(symbol)
            })
            .collect();
        store.set_markets(rows);
        let frame = balance_frame(&mut store);
        let (_, markets) = wire::sections(&frame)
            .find(|(kind, _)| *kind == section::MARKETS)
            .unwrap();
        let flags: Vec<_> = markets[4 + 3 * 16..4 + 3 * 16 + 12]
            .chunks(4)
            .map(|flag| u32::from_le_bytes(flag.try_into().unwrap()) & market_flag::ISOLATED_ONLY)
            .collect();
        assert_eq!(flags, [0, 0, market_flag::ISOLATED_ONLY]);
    }

    #[test]
    fn first_validated_zero_balance_is_published_once_with_loaded_status() {
        let mut store = Store::default();
        assert!(!store.loaded().balance);
        assert!(
            crate::wire::sections(&balance_frame(&mut store))
                .next()
                .is_none()
        );
        store.set_balance(Balance::default());
        assert!(store.loaded().balance);
        let frame = balance_frame(&mut store);
        let (_, payload) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::BALANCE)
            .expect("the first validated balance needs numeric evidence even when zero");
        assert_eq!(&payload[..32], &[0_u8; 32]);
        assert!(crate::wire::sections(&frame).any(|(kind, _)| kind == section::STATUS));
        store.set_balance(Balance::default());
        assert!(
            crate::wire::sections(&balance_frame(&mut store))
                .next()
                .is_none()
        );
    }

    #[test]
    fn spot_currency_tail_preserves_full_and_reserved_holdings() {
        let mut store = Store::default();
        assert_eq!(store.currency_balances(), None);
        let holdings = vec![CurrencyBalance {
            currency: "BTC".into(),
            balance: Balance {
                total: 2.,
                free: 1.25,
                used: 0.75,
                upnl: 0.,
            },
        }];
        store.set_currency_balances(holdings.clone());
        let frame = balance_frame(&mut store);
        let (_, payload) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        assert_eq!(payload.len(), 88);
        assert_eq!(u32::from_le_bytes(payload[32..36].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(payload[40..44].try_into().unwrap()), 1);
        let value = |offset| f64::from_le_bytes(payload[offset..offset + 8].try_into().unwrap());
        assert_eq!(
            (value(56), value(64), value(72), value(80)),
            (2., 1.25, 0.75, 0.)
        );
        assert_eq!(store.currency_balances(), Some(holdings.as_slice()));
        store.set_currency_balances(holdings);
        assert!(
            crate::wire::sections(&balance_frame(&mut store))
                .next()
                .is_none()
        );
        store.set_currency_balances(vec![]);
        let frame = balance_frame(&mut store);
        let (_, payload) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        assert_eq!(payload.len(), 48);
        assert_eq!(u32::from_le_bytes(payload[40..44].try_into().unwrap()), 0);
    }

    #[test]
    fn collateral_tail_preserves_legacy_balance_and_empty_means_clear() {
        let mut store = Store::default();
        let balance = Balance {
            used: 1.0,
            free: 2.0,
            total: 3.0,
            upnl: 4.0,
        };
        assert_eq!(store.coin_balances(), None);
        store.set_balance(balance.clone());
        let legacy = balance_frame(&mut store);
        let (_, payload) = crate::wire::sections(&legacy)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        assert_eq!(payload.len(), 32);
        let scalars = payload.to_vec();

        store.set_coin_balances(vec![]);
        assert_eq!(store.coin_balances(), Some([].as_slice()));
        let cleared = balance_frame(&mut store);
        let (_, payload) = crate::wire::sections(&cleared)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        assert_eq!(payload.len(), 40);
        assert_eq!(&payload[..32], scalars);
        assert_eq!(u32::from_le_bytes(payload[32..36].try_into().unwrap()), 0);
        store.set_coin_balances(vec![]);
        assert!(
            crate::wire::sections(&balance_frame(&mut store))
                .next()
                .is_none()
        );
        store.set_balance(balance);
        assert!(
            crate::wire::sections(&balance_frame(&mut store))
                .next()
                .is_none()
        );
    }

    #[test]
    fn collateral_changes_flush_columns_without_rewriting_aggregate_balance() {
        let mut store = Store::default();
        let coins = vec![
            CoinBalance {
                base: "BTC".into(),
                amount: 0.25,
                notional: 12_500.0,
            },
            CoinBalance {
                base: "ETH".into(),
                amount: 2.0,
                notional: 5_000.0,
            },
        ];
        store.set_coin_balances(coins.clone());
        assert_eq!(store.coin_balances(), Some(coins.as_slice()));
        let frame = balance_frame(&mut store);
        let (_, payload) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        let word = |at| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
        let value = |at| f64::from_le_bytes(payload[at..at + 8].try_into().unwrap());
        assert_eq!(payload.len(), 80);
        assert_eq!(word(32), 2);
        assert_eq!((word(36), word(40)), (0, 1));
        assert_eq!((value(48), value(56)), (0.25, 2.0));
        assert_eq!((value(64), value(72)), (12_500.0, 5_000.0));
        let (_, strings) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::STRINGS)
            .unwrap();
        assert_eq!(u32::from_le_bytes(strings[..4].try_into().unwrap()), 2);
        assert_eq!(&strings[16..22], b"BTCETH");

        store.set_coin_balances(coins.clone());
        assert!(
            crate::wire::sections(&balance_frame(&mut store))
                .next()
                .is_none()
        );
        let mut changed = coins;
        changed[0].notional = 12_501.0;
        store.set_coin_balances(changed);
        assert!(store.take_pending().changes.balance);
        // A full snapshot must also retain collateral even after dirty state drains.
        let mut writer = FrameWriter::new(vec![], 0.0);
        store.write(&store.everything(), &mut writer);
        let snapshot = writer.finish();
        let (_, payload) = crate::wire::sections(&snapshot)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        assert_eq!(
            f64::from_le_bytes(payload[64..72].try_into().unwrap()),
            12_501.0
        );
    }
    #[test]
    fn settings_ack_preserves_venue_reported_position_leverage() {
        use crate::model::{PositionMode, PositionSide};
        let setters: [fn(&mut Store, MarketSetting); 3] = [
            |store, setting| store.update_setting("BTC", |current| *current = setting),
            |store, setting| store.set_settings([(0, setting)]),
            |store, setting| store.replace_settings([("BTC", setting)]),
        ];
        for set in setters {
            for mode in [MarginType::Cross, MarginType::Isolated] {
                for side in [PositionSide::Long, PositionSide::Short] {
                    let mut store = Store::default();
                    store.set_markets(vec![market("BTC")]);
                    let position = Position {
                        id: "venue-position".into(),
                        symbol: "BTC".into(),
                        side,
                        entry_price: 100.,
                        notional: 200.,
                        leverage: 10.,
                        margin_type: Some(mode),
                        position_mode: Some(PositionMode::Hedged),
                        unrealized_pnl: 7.,
                        realized_pnl: None,
                        contracts: 2.,
                        liquidation_price: 50.,
                        margin_size: None,
                        last_update: None,
                    };
                    store.set_positions(vec![position.clone()]);
                    store.take_pending();
                    let setting = MarketSetting {
                        leverage: 12.,
                        margin_type: Some(mode),
                        buy_leverage: Some(20.),
                        sell_leverage: Some(30.),
                    };
                    set(&mut store, setting);
                    assert_eq!(store.setting("BTC"), Some(setting));
                    assert_eq!(store.positions(), [position]);
                    let pending = store.take_pending();
                    assert!(pending.changes.settings);
                    assert!(!pending.changes.positions);
                    // A settings ACK must not publish a fictitious position change.
                    set(&mut store, setting);
                    assert!(!store.take_pending().changes.positions);
                }
            }
        }
    }

    fn market_position_store() -> Store {
        use crate::model::{Limits, MinMax, PositionSide, Precision};
        let mut store = Store::default();
        store.set_markets(vec![Market {
            id: "1234567890123456789012345678901234567890".into(),
            symbol: "1234567890123456789012345678901234567890".into(),
            pretty_symbol: None,
            base: "Yes".into(),
            quote: "pUSD".into(),
            active: true,
            precision: Precision {
                amount: 0.01,
                price: 0.001,
            },
            limits: Limits {
                amount: MinMax {
                    min: 5.0,
                    max: f64::INFINITY,
                },
                leverage: MinMax { min: 1.0, max: 1.0 },
                price: None,
            },
            contract_size: None,
            is_expiring: None,
            is_inverse: None,
            is_spot: Some(true),
            is_perpetual: None,
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }]);
        store.set_positions(vec![Position {
            id: "outcome-holding".into(),
            symbol: store.markets[0].symbol.clone(),
            side: PositionSide::Long,
            entry_price: 0.4,
            notional: 6.0,
            leverage: 1.0,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 2.0,
            realized_pnl: None,
            contracts: 10.0,
            liquidation_price: 0.0,
            margin_size: None,
            last_update: None,
        }]);
        store
    }

    /// TEAL-933: part of the account, a failed read or a read sent before the gap ends nothing.
    #[test]
    fn stale_orders_clear_only_once_every_part_is_listed_after_the_gap() {
        const ACCOUNT: &[&str] = &["regular", "stop"];
        let mut store = Store::default();
        store.set_orders(Vec::new());
        store.mark_orders_stale(10.);
        store.set_orders_loaded();
        store.set_orders_part(Vec::new(), None);
        store.set_orders_part(Vec::new(), Some(("stop", ACCOUNT)));
        store.set_orders_part(Vec::new(), Some(("stop", ACCOUNT)));
        assert!(store.loaded().orders_stale);
        store.mark_orders_stale(20.);
        store.set_orders_part(Vec::new(), Some(("regular", ACCOUNT)));
        assert!(
            store.loaded().orders_stale,
            "a new gap forgets earlier parts"
        );
        store.set_orders_part(Vec::new(), Some(("stop", ACCOUNT)));
        assert!(!store.loaded().orders_stale);

        store.mark_orders_stale(30.);
        let mut read = |sent: f64, key: &str, unproven: &[String]| {
            let mark = OrderReadMark {
                seq: store.order_read_sequence(),
                sent,
                epoch: 0,
            };
            let scope = OrderReadScope::Account {
                key,
                account: ACCOUNT,
            };
            store.commit_orders_read(mark, scope, |_| true, Vec::new(), unproven);
            store.loaded().orders_stale
        };
        assert!(read(30., "regular", &[]));
        assert!(read(29., "stop", &[]), "sent before the gap");
        assert!(read(31., "stop", &[String::new()]), "partly unreadable");
        assert!(read(31., "stop", &["BTC".into()]), "an unreadable market");
        assert!(!read(31., "stop", &[]));
    }

    /// TEAL-992: an order the SDK can't read holds its own symbol; anything else holds the account.
    #[test]
    fn an_unreadable_order_makes_only_its_symbol_stale() {
        let mut store = Store::default();
        store.mark_orders_stale_on("BTC");
        assert!(!store.loaded().orders_stale, "nothing loaded to be stale");
        store.set_orders(Vec::new());
        let fresh = store.orders_freshness();
        store.mark_orders_stale_on("BTC");
        assert!(
            store.loaded().orders_stale,
            "older readers see the whole flag"
        );
        assert!(store.orders_stale_for("BTC") && !store.orders_stale_for("ETH"));
        assert!(!store.orders_stale_everywhere());
        let held = store.orders_freshness();
        assert_ne!(held, fresh, "a view read before it is spoilt");
        store.mark_orders_stale_on("BTC");
        assert_eq!(store.orders_freshness(), held, "the same symbol again");

        // Rows kept after a failed read change nothing; a gap takes the whole account.
        store.set_orders_part(Vec::new(), None);
        assert!(!store.orders_stale_for("ETH"));
        store.mark_orders_stale(10.);
        assert!(store.orders_stale_everywhere() && store.orders_stale_for("ETH"));
        store.mark_orders_stale_on("BTC");
        assert!(
            store.orders_stale_everywhere(),
            "one symbol narrows nothing"
        );

        // Only a list read since the gap leaves the unreadable symbols alone.
        assert!(!store.orders_listed_except(9., &["BTC".into()]));
        assert!(store.orders_stale_everywhere());
        assert!(store.orders_listed_except(11., &["ETH".into(), "BTC".into(), "ETH".into()]));
        assert_eq!(store.orders_stale_symbols().len(), 2);
        store.retain_orders_stale_symbols(|symbol| symbol == "ETH");
        assert!(store.orders_stale_for("ETH") && !store.orders_stale_for("BTC"));
        store.retain_orders_stale_symbols(|_| false);
        assert!(
            store.orders_stale_for("ETH"),
            "the last waits for a whole list"
        );
        store.set_orders(Vec::new());
        assert!(!store.loaded().orders_stale && store.orders_stale_symbols().is_empty());
        store.mark_orders_stale(20.);
        assert!(
            store.orders_stale_everywhere(),
            "no symbol outlives its hold"
        );
    }

    /// TEAL-935: a gap read over with the same rows moves no `orders_revision`, so only the
    /// freshness generation tells a view confirmed before the gap from one after it.
    #[test]
    fn a_gap_read_over_with_identical_rows_still_moves_the_freshness_generation() {
        const ACCOUNT: &[&str] = &["all"];
        let mut store = Store::default();
        store.set_orders(Vec::new());
        let (revision, freshness) = (store.orders_revision(), store.orders_freshness());
        store.mark_orders_stale(10.);
        let mark = OrderReadMark {
            seq: store.order_read_sequence(),
            sent: 11.,
            epoch: 0,
        };
        let scope = OrderReadScope::Account {
            key: "all",
            account: ACCOUNT,
        };
        store.commit_orders_read(mark, scope, |_| true, Vec::new(), &[]);
        assert!(!store.loaded().orders_stale);
        assert_eq!(store.orders_revision(), revision);
        assert_ne!(store.orders_freshness(), freshness);
    }

    /// A market that changed while the list was out keeps its old rows, so a stop only the list
    /// showed is still missing.
    #[test]
    fn a_list_refused_for_one_market_leaves_orders_stale() {
        const ACCOUNT: &[&str] = &["all"];
        let mut store = Store::default();
        store.set_orders(Vec::new());
        store.mark_orders_stale(10.);
        let read = |store: &mut Store, seq: u64| {
            let mark = OrderReadMark {
                seq,
                sent: 11.,
                epoch: 0,
            };
            let scope = OrderReadScope::Account {
                key: "all",
                account: ACCOUNT,
            };
            let rows = vec![snapshot_order("pushed"), snapshot_order("stop")];
            store.commit_orders_read(mark, scope, |_| true, rows, &[])
        };
        let sent = store.order_read_sequence();
        store.upsert_order(snapshot_order("pushed"));
        assert_eq!(
            read(&mut store, sent).as_deref(),
            Some(&["BTC/USDT".to_owned()][..])
        );
        assert!(store.order("stop").is_none() && store.loaded().orders_stale);
        let sent = store.order_read_sequence();
        assert_eq!(read(&mut store, sent).as_deref(), Some(&[][..]));
        assert!(store.order("stop").is_some() && !store.loaded().orders_stale);
    }

    /// Lands a positions list asked for at `sent`, or a stream's.
    fn list_positions(store: &mut Store, sent: Option<f64>, complete: bool) -> bool {
        store.note_read_landing(sent);
        store.set_positions(Vec::new());
        store.reconcile_positions(complete);
        store.note_read_landing(None);
        store.loaded().positions_stale
    }

    /// TEAL-1099: only a list asked for after the gap, or streamed since, ends it.
    #[test]
    fn stale_positions_clear_only_on_a_list_asked_for_after_the_gap() {
        let mut store = Store::default();
        store.mark_positions_stale(10.);
        assert!(!store.loaded().positions_stale, "nothing to be stale");
        assert!(list_positions(&mut store, Some(9.), true), "asked before");
        assert!(store.loaded().positions && store.positions_complete());
        store.set_positions(Vec::new());
        assert!(store.loaded().positions_stale, "rows alone prove nothing");
        assert!(!list_positions(&mut store, Some(11.), false));
        assert!(
            !store.positions_complete(),
            "a row it could not read is `positions_complete`'s to tell"
        );
        assert!(
            list_positions(&mut store, Some(9.), true),
            "an older one that lands later replaces it"
        );

        store.mark_positions_stale(20.);
        assert!(store.loaded().positions_stale && !store.loaded().orders_stale);
        assert!(!list_positions(&mut store, None, true), "from the stream");

        // one built from several reads is as old as the first of them, landed before the gap or since
        store.note_read_landing(Some(29.));
        store.mark_positions_stale(30.);
        assert!(list_positions(&mut store, Some(31.), true));
        assert!(!list_positions(&mut store, Some(32.), true));
        store.mark_positions_stale(35.);
        store.note_read_landing(Some(34.));
        assert!(list_positions(&mut store, Some(36.), true));
        assert!(!list_positions(&mut store, Some(37.), true));

        store.mark_positions_stale(40.);
        store.reset_account();
        assert!(!store.loaded().positions_stale);
    }

    /// A part's clean read from before the gap still counts as complete, never as listed since.
    #[test]
    fn stale_positions_clear_only_once_every_part_is_listed_after_the_gap() {
        const ACCOUNT: &[&str] = &["core", "dex"];
        let mut store = Store::default();
        store.set_positions(Vec::new());
        store.mark_positions_stale(10.);
        let mut land = |sent: f64, part: &str| {
            store.note_read_landing(Some(sent));
            store.reconcile_positions_part(true, &[], part, ACCOUNT);
            store.note_read_landing(None);
            store.loaded().positions_stale
        };
        assert!(land(11., "core"));
        assert!(land(12., "core"));
        assert!(land(9., "dex"), "sent before the gap");
        assert!(!land(13., "dex"));
        assert!(land(9., "core"), "sent before the gap");
    }

    /// Another part's list says nothing of this one's first page, which landed before the gap.
    #[test]
    fn a_part_listed_across_the_gap_stays_stale_whatever_part_lands_between() {
        const ACCOUNT: &[&str] = &["linear", "inverse"];
        let mut store = Store::default();
        store.set_positions(Vec::new());
        let list = |store: &mut Store, sent: f64, part: &str| {
            store.note_read_landing(Some(sent));
            store.reconcile_positions_part(true, &[], part, ACCOUNT);
            store.note_read_landing(None);
            store.loaded().positions_stale
        };
        list(&mut store, 1., "linear");
        list(&mut store, 1., "inverse");
        store.note_read_landing(Some(8.));
        store.mark_positions_stale(10.);
        assert!(list(&mut store, 11., "inverse"));
        assert!(list(&mut store, 12., "inverse"));
        assert!(list(&mut store, 13., "linear"), "its first page is older");
        assert!(!list(&mut store, 14., "linear"));
    }

    #[test]
    fn a_spot_account_holds_no_positions_for_a_gap_to_hide() {
        let mut store = Store::default();
        store.mark_positions_stale(5.);
        store.set_no_positions();
        assert!(store.positions_complete() && !store.loaded().positions_stale);
        store.mark_positions_stale(10.);
        assert!(!store.loaded().positions_stale);
    }

    /// TEAL-566: a sale over a size cap counts only coins read since the gap.
    #[test]
    fn currency_balances_are_current_only_once_read_whole_after_the_gap() {
        let mut store = Store::default();
        assert!(!store.currency_balances_current(), "nothing read yet");
        store.set_balance(Balance::default());
        assert!(store.currency_balances_current());
        let read = |store: &mut Store, sent: Option<f64>| {
            store.note_read_landing(sent);
            store.currency_balances_read();
            store.note_read_landing(None);
            store.currency_balances_current()
        };
        // An account without positions, as a spot one is, has the gap all the same.
        store.set_no_positions();
        store.mark_currency_balances_stale(10.);
        store.set_currency_balances(Vec::new());
        assert!(!store.currency_balances_current(), "rows prove nothing");
        assert!(!read(&mut store, None), "a stream lists only what changed");
        assert!(!read(&mut store, Some(9.)), "asked before the gap");
        assert!(read(&mut store, Some(10.)));
        store.mark_currency_balances_stale(11.);
        store.currency_balances_streamed();
        // The reopened stream moves the gap on, and only one still open.
        store.renew_currency_balances_gap(12.);
        assert!(store.currency_balances_current());
        store.mark_currency_balances_stale(20.);
        store.renew_currency_balances_gap(25.);
        assert!(!read(&mut store, Some(24.)));
        assert!(read(&mut store, Some(26.)));
        store.mark_currency_balances_stale(30.);
        store.reset_account();
        store.set_balance(Balance::default());
        assert!(store.currency_balances_current());
    }

    #[test]
    fn positions_keep_their_place_whatever_order_an_update_lists_them_in() {
        let mut store = market_position_store();
        let template = store.positions()[0].clone();
        let row = |id: &str, contracts: f64| Position {
            id: id.into(),
            contracts,
            notional: contracts,
            ..template.clone()
        };
        let ids = |store: &Store| -> Vec<String> {
            store.positions().iter().map(|p| p.id.clone()).collect()
        };
        store.set_positions(vec![]);
        store.set_positions(vec![row("B", 1.), row("A", 1.), row("C", 1.)]);
        assert_eq!(ids(&store), ["B", "A", "C"]);
        // A fill's rebuilt list, then a venue snapshot in the venue's own order.
        store.set_positions(vec![row("A", 1.), row("C", 1.), row("B", 2.)]);
        assert_eq!(ids(&store), ["B", "A", "C"]);
        assert_eq!(store.positions()[0].contracts, 2.);
        store.set_positions(vec![row("A", 3.), row("B", 2.), row("C", 1.)]);
        assert_eq!(ids(&store), ["B", "A", "C"]);
        store.upsert_position(row("A", 4.));
        // New rows go last, in the order they came, and a closed row moves nothing else.
        store.set_positions(vec![row("E", 1.), row("C", 1.), row("D", 1.), row("B", 1.)]);
        assert_eq!(ids(&store), ["B", "C", "E", "D"]);
        // A reconnect replaces the account with the source's list; the rows are the same ones.
        store.reset_account();
        store.reset_account();
        store.set_positions(vec![row("D", 1.), row("F", 1.), row("C", 1.), row("B", 1.)]);
        assert_eq!(ids(&store), ["B", "C", "D", "F"]);
        // Closed and opened again is a new row.
        store.set_positions(vec![]);
        store.set_positions(vec![row("D", 1.), row("B", 1.)]);
        assert_eq!(ids(&store), ["D", "B"]);
    }

    #[test]
    fn position_completeness_requires_a_clean_census_and_survives_only_sound_updates() {
        let mut store = market_position_store();
        assert!(!store.positions_complete());
        store.reconcile_positions(true);
        assert!(store.positions_complete());
        let mut row = store.positions()[0].clone();
        row.contracts = 0.0;
        row.notional = 100.0;
        store.upsert_position(row.clone());
        assert_eq!(store.positions(), &[row.clone()]);
        assert!(!store.positions_complete());
        store.reconcile_positions(true);
        assert!(
            !store.positions_complete(),
            "inconsistent quantities cannot prove completeness"
        );
        store.update_positions(|row| row.unrealized_pnl = 1.0);
        assert_eq!(store.positions()[0].notional, 100.0);
        store.update_positions(|row| {
            row.contracts = 0.0;
            row.notional = 0.0;
        });
        assert!(store.positions().is_empty());
        assert!(
            !store.positions_complete(),
            "deltas cannot repair a missing census"
        );
        store.set_positions(vec![]);
        assert!(store.loaded().positions);
        assert!(!store.positions_complete());
        store.reconcile_positions(true);
        let frame = balance_frame(&mut store);
        let (_, status) = wire::sections(&frame)
            .find(|(kind, _)| *kind == section::STATUS)
            .unwrap();
        assert_ne!(
            u32::from_le_bytes(status[..4].try_into().unwrap()) & loaded_flag::POSITIONS_COMPLETE,
            0
        );
        store.invalidate_positions();
        assert!(!store.positions_complete());
        store.reconcile_positions(true);
        store.reset_account();
        assert!(!store.positions_complete());
    }

    /// TEAL-1258: one position on a market the SDK does not list says nothing of the others.
    #[test]
    fn a_position_on_an_unlisted_market_leaves_the_others_proven() {
        let mut store = market_position_store();
        let (symbol, id) = {
            let market = &store.markets()[0];
            (market.symbol.clone(), market.id.clone())
        };
        let names =
            |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        let unlisted = names(&["NEW-PERP", "ANEW-PERP", "NEW-PERP"]);
        store.reconcile_positions_except(true, &unlisted);
        assert!(!store.positions_complete(), "something is missing");
        let except: Vec<&str> = store
            .positions_complete_except()
            .iter()
            .map(|n| &**n)
            .collect();
        assert_eq!(except, ["ANEW-PERP", "NEW-PERP"]);
        assert!(store.positions_complete_for(&symbol));
        for unknown in ["NEW-PERP", "ANEW-PERP", "OTHER-PERP"] {
            assert!(!store.positions_complete_for(unknown));
        }

        // a sound update keeps it, as it keeps a complete list
        let row = store.positions()[0].clone();
        store.upsert_position(row.clone());
        assert!(store.positions_complete_for(&symbol));

        // a row naming nothing, a listed market, or a read that did not hold
        for (read, missing) in [
            (true, names(&["NEW-PERP", ""])),
            (true, names(&["NEW-PERP", &symbol])),
            (true, names(&["NEW-PERP", &id])),
            (false, names(&["NEW-PERP"])),
        ] {
            store.reconcile_positions_except(true, &unlisted);
            store.reconcile_positions_except(read, &missing);
            assert!(store.positions_complete_except().is_empty(), "{missing:?}");
            assert!(!store.positions_complete_for(&symbol), "{missing:?}");
        }
        let many: Vec<String> = (0..=MAX_POSITIONS_EXCEPT)
            .map(|n| format!("P{n}"))
            .collect();
        store.reconcile_positions_except(true, &many[1..]);
        assert!(store.positions_complete_for(&symbol));
        store.reconcile_positions_except(true, &many);
        assert!(!store.positions_complete_for(&symbol), "too many to name");
        store.reconcile_positions_except(true, &unlisted);
        store.reconcile_positions(true);
        assert!(store.positions_complete() && store.positions_complete_except().is_empty());

        // rows alone, an unreadable row and a reset each take it away
        let clears: [fn(&mut Store); 3] = [
            |store| store.set_positions(Vec::new()),
            |store| store.invalidate_positions(),
            |store| store.reset_account(),
        ];
        for clear in clears {
            store.set_positions(vec![row.clone()]);
            store.reconcile_positions_except(true, &unlisted);
            assert!(store.positions_complete_for(&symbol));
            clear(&mut store);
            assert!(store.positions_complete_except().is_empty());
            assert!(!store.positions_complete_for(&symbol));
        }
    }

    /// TEAL-1258: once its market is listed the missing position can be shown, so it is no exception.
    #[test]
    fn listing_the_missing_market_ends_the_exception() {
        let mut store = market_position_store();
        store.reconcile_positions_except(true, &["NEW-PERP".to_owned()]);
        let mut markets = store.markets().to_vec();
        store.set_markets(markets.clone());
        assert_eq!(store.positions_complete_except().len(), 1);
        let mut listed = markets[0].clone();
        listed.symbol = "NEWUSD".into();
        listed.id = "NEW-PERP".into();
        markets.push(listed);
        store.set_markets(markets);
        assert!(store.positions_complete_except().is_empty() && !store.positions_complete());
    }

    /// TEAL-1258: a name given by a read older than a listing may be the listed market's, however
    /// the venue writes it, so it proves nothing until every part was asked for again.
    #[test]
    fn a_market_listed_after_the_read_went_out_leaves_its_names_proving_nothing() {
        for (account, listed_again) in [
            (&[""][..], &[(30., "")][..]),
            (&["a", "b"], &[(30., "a"), (15., "b"), (30., "b")]),
        ] {
            let mut store = market_position_store();
            let btc = store.markets()[0].symbol.clone();
            let land = |store: &mut Store, sent: f64, part: &str, missing: &[String]| {
                store.note_read_landing(Some(sent));
                store.reconcile_positions_part(true, missing, part, account);
                store.note_read_landing(None);
                store.positions_complete_for(&btc)
            };
            let missing = ["PERP_NEW_USDC".to_owned()];
            for part in account {
                assert!(land(&mut store, 10., part, &missing));
            }
            store.set_clock(20.);
            let mut markets = store.markets().to_vec();
            let mut new = markets[0].clone();
            (new.symbol, new.id) = ("NEWUSDC".into(), "NEWUSDC".into());
            markets.push(new);
            store.set_markets(markets);
            // sent before the listing, or in the same instant
            for part in account {
                for sent in [15., 20.] {
                    assert!(!land(&mut store, sent, part, &missing));
                    assert!(!store.positions_complete_for("NEWUSDC"));
                    assert!(store.positions_outlisted());
                }
            }
            // a list missing nothing needs no name
            assert!(land(&mut store, 15., account[0], &[]));
            assert!(store.positions_complete() && !store.positions_outlisted());
            let (last, before) = listed_again.split_last().unwrap();
            for (sent, part) in before {
                assert!(!land(&mut store, *sent, part, &missing), "{sent} {part}");
            }
            assert!(land(&mut store, last.0, last.1, &missing));
            assert!(!store.positions_outlisted());
        }
    }

    /// TEAL-1071: a list built from several reads is as old as the first of them that was asked for.
    #[cfg(all(feature = "order-locks", not(target_arch = "wasm32")))]
    #[test]
    fn a_list_built_from_several_reads_is_dated_by_the_oldest() {
        let mut store = Store::default();
        let land = |store: &mut Store, sent: f64, proves: bool| {
            store.note_read_landing(Some(sent));
            if proves {
                store.set_positions(Vec::new());
                store.reconcile_positions(true);
            }
            store.note_read_landing(None);
            store.positions_requested_at()
        };
        assert_eq!(land(&mut store, 10., false), None);
        assert_eq!(land(&mut store, 40., true), Some(10.));
        assert_eq!(land(&mut store, 50., true), Some(50.));
        // a list from a stream keeps the date of the last read that proved one, and is counted
        assert_eq!(store.positions_undated(), 0);
        store.set_positions(Vec::new());
        store.reconcile_positions(false);
        assert_eq!(store.positions_undated(), 0);
        store.reconcile_positions(true);
        assert_eq!(store.positions_requested_at(), Some(50.));
        assert_eq!(store.positions_undated(), 1);
        store.reset_account();
        assert_eq!(store.positions_requested_at(), None);
    }

    #[test]
    fn underlying_tokens_ride_their_own_section_and_reset_with_the_market_table() {
        let mut store = market_position_store();
        let legacy = balance_frame(&mut store);
        let token = crate::model::UnderlyingToken {
            market: 0,
            name: "UBTC".into(),
            full_name: None,
        };
        store.set_underlying_tokens(vec![token.clone()]);
        let frame = balance_frame(&mut store);
        let payload = |bytes: &[u8], kind| {
            wire::sections(bytes)
                .find(|(k, _)| *k == kind)
                .unwrap()
                .1
                .to_vec()
        };
        assert_eq!(
            payload(&legacy, section::MARKETS),
            payload(&frame, section::MARKETS)
        );
        let words = payload(&frame, section::UNDERLYING_TOKENS);
        let word = |at| u32::from_le_bytes(words[at..at + 4].try_into().unwrap());
        assert_eq!((word(0), word(4)), (1, 0));
        assert_ne!(word(8), wire::NONE);
        assert_eq!(word(12), wire::NONE, "an absent full name stays absent");
        store.set_underlying_tokens(vec![token]);
        assert!(!store.take_pending().changes.markets);
        store.set_markets(store.markets.clone());
        assert!(store.underlying_tokens().is_none());
    }

    #[test]
    fn semantic_labels_preserve_empty_absent_and_refresh_without_numeric_changes() {
        let mut store = market_position_store();
        let legacy = balance_frame(&mut store);
        let labels = InstrumentClassification {
            market: 0,
            symbol_type: Some(String::new()),
            market_region: None,
            underlying_ticker: Some("株式".into()),
        };
        store.set_instrument_classifications(vec![labels.clone()]);
        let frame = balance_frame(&mut store);
        let payload = |bytes: &[u8], kind| {
            wire::sections(bytes)
                .find(|(k, _)| *k == kind)
                .unwrap()
                .1
                .to_vec()
        };
        assert_eq!(
            payload(&legacy, section::MARKETS),
            payload(&frame, section::MARKETS)
        );
        let words = payload(&frame, section::INSTRUMENT_CLASSIFICATIONS);
        let word = |at| u32::from_le_bytes(words[at..at + 4].try_into().unwrap());
        assert_eq!((word(0), word(4)), (1, 0));
        assert_ne!(word(8), wire::NONE);
        assert_eq!(word(12), wire::NONE);
        assert_ne!(word(16), wire::NONE);
        store.set_instrument_classifications(vec![labels]);
        assert!(!store.take_pending().changes.markets);
        store.set_instrument_classifications(vec![]);
        let cleared = balance_frame(&mut store);
        assert_eq!(
            &payload(&cleared, section::INSTRUMENT_CLASSIFICATIONS)[..4],
            &[0; 4]
        );
        store.set_markets(store.markets.clone());
        assert!(store.instrument_classifications().is_none());
        assert!(
            wire::sections(&balance_frame(&mut store))
                .all(|(k, _)| k != section::INSTRUMENT_CLASSIFICATIONS)
        );
    }

    #[test]
    fn derivative_terms_are_optional_and_position_greeks_never_resurrect_on_reopen() {
        let mut store = market_position_store();
        store.set_derivative_products(vec![DerivativeProduct {
            market: 0,
            kind: ProductKind::Call,
            underlying: "BTC".into(),
            expiry: None,
            strike: Some(100_000.0),
            settlement_asset: None,
            premium_asset: None,
            style: None,
            settlement: None,
            chain: None,
            index: None,
            settlement_price: None,
        }]);
        let metadata = PositionGreeks {
            position_id: store.positions[0].id.clone(),
            greeks: crate::model::OptionGreeks {
                delta: Some(0.5),
                gamma: Some(0.01),
                vega: Some(2.0),
                theta: Some(-3.0),
                rho: None,
                convention: crate::model::GreekConvention::BsQuote,
                units: "native".into(),
            },
        };
        store.set_position_greeks(vec![metadata.clone()]);
        let frame = balance_frame(&mut store);
        assert!(wire::sections(&frame).any(|(k, _)| k == section::DERIVATIVE_PRODUCTS));
        let (_, greeks) = wire::sections(&frame)
            .find(|(k, _)| *k == section::POSITION_GREEKS)
            .unwrap();
        // count, two refs, pad; five f64 columns; one convention code, pad.
        assert_eq!(greeks.len(), 64);
        let column = |at: usize| f64::from_le_bytes(greeks[at..at + 8].try_into().unwrap());
        assert_eq!(column(16), 0.5);
        assert!(column(48).is_nan(), "unpublished rho is NaN, never zero");
        assert_eq!(word(greeks, 56), 1, "bsQuote");
        let position = store.positions[0].clone();
        store.set_positions(vec![]);
        assert_eq!(store.position_greeks(), Some([].as_slice()));
        store.upsert_position(position);
        assert_eq!(store.position_greeks(), Some([].as_slice()));
        store.set_position_greeks(vec![metadata]);
        store.set_markets(store.markets.clone());
        assert!(store.derivative_products().is_none());
    }

    #[test]
    fn position_greeks_prune_on_every_close_path_and_preserve_ids_without_resurrection() {
        fn assert_position_id_frame(store: &Store) {
            let mut writer = FrameWriter::new(vec![], 0.0);
            store.write_positions(&mut writer);
            let frame = writer.finish();
            let (_, positions) = wire::sections(&frame)
                .find(|(kind, _)| *kind == section::POSITIONS)
                .unwrap();
            // Revision two appends exact ID and symbol after numeric columns.
            assert_eq!(positions.len(), 112);
            assert_eq!(
                frame_string(&frame, word(positions, 104)),
                store.positions()[0].id,
            );
            assert_eq!(
                frame_string(&frame, word(positions, 108)),
                store.positions()[0].symbol,
            );
        }

        for close in ["set_positions", "upsert_position", "update_positions"] {
            let mut store = market_position_store();
            let position = store.positions()[0].clone();
            assert!(position.position_mode.is_none());
            assert!(!store.position_ids);
            store.set_position_greeks(vec![PositionGreeks {
                position_id: position.id.clone(),
                greeks: crate::model::OptionGreeks {
                    delta: Some(0.5),
                    gamma: Some(0.01),
                    vega: Some(2.0),
                    theta: Some(-3.0),
                    rho: None,
                    convention: crate::model::GreekConvention::BsQuote,
                    units: "native".into(),
                },
            }]);
            assert_position_id_frame(&store);
            store.take_pending();

            match close {
                "set_positions" => store.set_positions(vec![]),
                "upsert_position" => {
                    let mut closed = position.clone();
                    closed.contracts = 0.0;
                    closed.notional = 0.0;
                    store.upsert_position(closed);
                }
                "update_positions" => store.update_positions(|row| {
                    row.contracts = 0.0;
                    row.notional = 0.0;
                }),
                _ => unreachable!(),
            }
            assert!(store.positions().is_empty(), "{close}");
            assert_eq!(store.position_greeks(), Some([].as_slice()), "{close}");
            let cleared = balance_frame(&mut store);
            let (_, greeks) = wire::sections(&cleared)
                .find(|(kind, _)| *kind == section::POSITION_GREEKS)
                .unwrap();
            assert_eq!(u32::from_le_bytes(greeks[..4].try_into().unwrap()), 0);

            store.upsert_position(position);
            assert_eq!(store.position_greeks(), Some([].as_slice()), "{close}");
            assert_position_id_frame(&store);
            let reopened = balance_frame(&mut store);
            let (_, greeks) = wire::sections(&reopened)
                .find(|(kind, _)| *kind == section::POSITION_GREEKS)
                .unwrap();
            assert_eq!(u32::from_le_bytes(greeks[..4].try_into().unwrap()), 0);
        }
    }

    #[cfg(feature = "prediction")]
    fn prediction_metadata() -> PredictionMarket {
        PredictionMarket {
            market: 0,
            condition_id: "0xcondition".into(),
            outcome: "Yes".into(),
            question: "Will café open?".into(),
            description: "An exact description".into(),
            end_date: "2026-12-31T00:00:00Z".into(),
            slug: "cafe-open".into(),
            tick_size: 0.001,
            neg_risk: true,
        }
    }

    #[test]
    #[cfg(feature = "prediction")]
    fn prediction_columns_preserve_ordinary_layout_and_full_snapshot_identity() {
        let mut store = market_position_store();
        let legacy = balance_frame(&mut store);
        let metadata = prediction_metadata();
        store.set_prediction_markets(vec![metadata.clone()]);
        store.set_prediction_holdings(vec![PredictionHolding {
            market: 0,
            redeemable: true,
            mergeable: false,
        }]);
        let mut writer = FrameWriter::new(vec![], 0.0);
        store.write(&store.everything(), &mut writer);
        let frame = writer.finish();
        for kind in [section::MARKETS, section::POSITIONS] {
            let old = wire::sections(&legacy).find(|(k, _)| *k == kind).unwrap().1;
            let new = wire::sections(&frame).find(|(k, _)| *k == kind).unwrap().1;
            let numeric_end = if kind == section::POSITIONS {
                88
            } else {
                old.len()
            };
            assert_eq!(
                &old[..numeric_end],
                &new[..numeric_end],
                "prediction metadata cannot shift numeric columns"
            );
        }
        assert_eq!(store.prediction_markets(), Some([metadata].as_slice()));
        let payload = wire::sections(&frame)
            .find(|(k, _)| *k == section::PREDICTION_MARKETS)
            .unwrap()
            .1;
        let word = |at| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
        assert_eq!(payload.len(), 48);
        assert_eq!((word(0), word(4), word(32)), (1, 0, 1));
        assert_eq!(
            f64::from_le_bytes(payload[40..48].try_into().unwrap()),
            0.001
        );
        let strings = wire::sections(&frame)
            .find(|(k, _)| *k == section::STRINGS)
            .unwrap()
            .1;
        let count = u32::from_le_bytes(strings[..4].try_into().unwrap()) as usize;
        let text = |index: usize| {
            let offset =
                |i| u32::from_le_bytes(strings[4 + i * 4..8 + i * 4].try_into().unwrap()) as usize;
            std::str::from_utf8(
                &strings[8 + count * 4 + offset(index)..8 + count * 4 + offset(index + 1)],
            )
            .unwrap()
        };
        assert_eq!(text(word(8) as usize), "0xcondition");
        assert_eq!(text(word(16) as usize), "Will café open?");
        let holdings = wire::sections(&frame)
            .find(|(k, _)| *k == section::PREDICTION_HOLDINGS)
            .unwrap()
            .1;
        assert_eq!(u32::from_le_bytes(holdings[8..12].try_into().unwrap()), 1);
    }

    #[test]
    #[cfg(feature = "prediction")]
    fn prediction_flags_survive_position_changes_but_never_resurrect_on_reopen() {
        let mut store = market_position_store();
        store.set_prediction_markets(vec![prediction_metadata()]);
        let holding = PredictionHolding {
            market: 0,
            redeemable: false,
            mergeable: true,
        };
        store.set_prediction_holdings(vec![holding]);
        store.take_pending();
        store.set_prediction_markets(vec![prediction_metadata()]);
        store.set_prediction_holdings(vec![holding]);
        let unchanged = store.take_pending();
        assert!(!unchanged.changes.markets && !unchanged.changes.positions);
        let positions = store.positions.clone();
        store.set_positions(positions.clone());
        assert_eq!(store.prediction_holdings(), Some([holding].as_slice()));
        store.update_positions(|position| {
            position.contracts = 0.0;
            position.notional = 0.0;
        });
        assert_eq!(store.prediction_holdings(), Some([].as_slice()));
        store.set_positions(positions);
        assert_eq!(store.prediction_holdings(), Some([].as_slice()));
        store.set_prediction_holdings(vec![holding]);
        let mut closed = store.positions[0].clone();
        closed.contracts = 0.0;
        closed.notional = 0.0;
        store.upsert_position(closed);
        assert_eq!(store.prediction_holdings(), Some([].as_slice()));
        store.set_prediction_markets(vec![]);
        let cleared = balance_frame(&mut store);
        let payload = wire::sections(&cleared)
            .find(|(k, _)| *k == section::PREDICTION_MARKETS)
            .unwrap()
            .1;
        assert_eq!(&payload[..4], &[0, 0, 0, 0]);
        store.set_markets(store.markets.clone());
        assert_eq!(store.prediction_markets(), None);
        assert_eq!(store.prediction_holdings(), None);
        let reset = balance_frame(&mut store);
        assert!(
            wire::sections(&reset).all(|(kind, _)| kind != section::PREDICTION_MARKETS
                && kind != section::PREDICTION_HOLDINGS)
        );
    }

    #[test]
    fn currency_columns_keep_all_balance_fields_and_explicitly_clear() {
        let mut store = Store::default();
        assert_eq!(store.currency_balances(), None);
        let currencies = vec![
            CurrencyBalance {
                currency: "USDT".into(),
                balance: Balance {
                    used: 1.0,
                    free: 2.0,
                    total: 3.0,
                    upnl: -4.0,
                },
            },
            CurrencyBalance {
                currency: "USDC".into(),
                balance: Balance {
                    used: 5.0,
                    free: 6.0,
                    total: 11.0,
                    upnl: 8.0,
                },
            },
        ];
        store.set_currency_balances(currencies.clone());
        assert_eq!(store.currency_balances(), Some(currencies.as_slice()));
        let frame = balance_frame(&mut store);
        let (_, payload) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        let word = |at| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
        let value = |at| f64::from_le_bytes(payload[at..at + 8].try_into().unwrap());
        assert_eq!(payload.len(), 120);
        assert_eq!(
            word(32),
            0,
            "currency-only frame retains an empty coin tail"
        );
        assert_eq!(word(40), 2);
        assert_eq!((word(44), word(48), word(52)), (1, 0, 1));
        assert_eq!((value(56), value(64)), (3.0, 11.0));
        assert_eq!((value(72), value(80)), (2.0, 6.0));
        assert_eq!((value(88), value(96)), (1.0, 5.0));
        assert_eq!((value(104), value(112)), (-4.0, 8.0));
        assert_eq!(
            store.coin_balances(),
            None,
            "wire padding does not invent store holdings"
        );
        store.set_currency_balances(currencies);
        assert!(
            crate::wire::sections(&balance_frame(&mut store))
                .next()
                .is_none()
        );
        store.set_currency_balances(vec![]);
        let frame = balance_frame(&mut store);
        let (_, payload) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        assert_eq!(payload.len(), 48);
        assert_eq!(u32::from_le_bytes(payload[40..44].try_into().unwrap()), 0);
        assert_eq!(store.currency_balances(), Some([].as_slice()));
    }

    #[test]
    fn currency_extension_follows_existing_collateral_and_survives_snapshot() {
        let mut store = Store::default();
        store.set_coin_balances(vec![CoinBalance {
            base: "BTC".into(),
            amount: 0.25,
            notional: 12500.0,
        }]);
        store.set_currency_balances(vec![CurrencyBalance {
            currency: "USDT".into(),
            balance: Balance {
                used: 1.0,
                free: 2.0,
                total: 3.0,
                upnl: 4.0,
            },
        }]);
        let frame = balance_frame(&mut store);
        let (_, payload) = crate::wire::sections(&frame)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        assert_eq!(payload.len(), 104);
        assert_eq!(u32::from_le_bytes(payload[32..36].try_into().unwrap()), 1);
        assert_eq!(
            f64::from_le_bytes(payload[40..48].try_into().unwrap()),
            0.25
        );
        assert_eq!(
            f64::from_le_bytes(payload[48..56].try_into().unwrap()),
            12500.0
        );
        assert_eq!(u32::from_le_bytes(payload[56..60].try_into().unwrap()), 1);
        let mut writer = FrameWriter::new(vec![], 0.0);
        store.write(&store.everything(), &mut writer);
        let snapshot = writer.finish();
        let (_, snapshot_payload) = crate::wire::sections(&snapshot)
            .find(|(kind, _)| *kind == section::BALANCE)
            .unwrap();
        assert_eq!(snapshot_payload.len(), payload.len());
        assert_eq!(&snapshot_payload[64..], &payload[64..]);
    }
}

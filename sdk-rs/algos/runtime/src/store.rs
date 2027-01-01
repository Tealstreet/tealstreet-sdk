use std::collections::HashMap;
#[cfg(any(feature = "product-semantics", feature = "ticker-interest"))]
use std::collections::HashSet;

use safe_cex_engine::model::{
    Balance, CoinBalance, InstrumentClassification, Loaded, Market, Order, Position, Ticker,
    UpdateIds,
};
use safe_cex_engine::order_minimum::OrderMinimums;
#[cfg(not(target_arch = "wasm32"))]
use safe_cex_engine::protective_amend::FRESH_TICKER_MS;
use safe_cex_engine::store::positions_cover;

use crate::projection::EngineRead;

/// The account state an algo reads, decoded from engine frames by the port.
/// It is a copy: an algo never mutates the engine's store.
#[derive(Clone, Debug, Default)]
pub struct AlgoStore {
    /// The venue name, for the few venue-specific rules ported from TS.
    pub venue: String,
    pub orders: Vec<Order>,
    #[cfg(not(target_arch = "wasm32"))]
    pub filled_stop_groups:
        Option<std::sync::Arc<std::collections::VecDeque<safe_cex_engine::model::FilledStopGroup>>>,
    pub positions: Vec<Position>,
    /// The engine's `Store::unified_account`: a known Bitget UTA account.
    pub unified_account: bool,
    /// The engine's `Store::second_positions`.
    pub second_positions: Vec<safe_cex_engine::model::SecondPosition>,
    /// The engine's `Store::positions_requested_at`.
    #[cfg(not(target_arch = "wasm32"))]
    pub positions_requested_at: Option<f64>,
    /// The engine's `Store::positions_undated`.
    #[cfg(not(target_arch = "wasm32"))]
    pub positions_undated: u64,
    /// The engine's `Store::positions_complete_except`.
    #[cfg(not(target_arch = "wasm32"))]
    pub positions_except: Vec<Box<str>>,
    pub tickers: HashMap<String, Ticker>,
    /// The engine's `Store::quoted_at` per ticker.
    #[cfg(not(target_arch = "wasm32"))]
    pub quoted_at: HashMap<String, f64>,
    #[cfg(not(target_arch = "wasm32"))]
    pub price_link: PriceLink,
    pub markets: HashMap<String, Market>,
    pub update_ids: UpdateIds,
    /// `None` until the account's first balance frame.
    pub balance: Option<Balance>,
    pub private_socket: PrivateSocketHealth,
    /// Per-coin holdings (TS `balance.coins`); `None` until a frame carries them.
    pub coins: Option<Vec<CoinBalance>>,
    /// Per-currency balances (TS `balance.currencies`); `None` until the venue reports them. Only
    /// the native server's Auto SL resident reads them here (TEAL-1091).
    #[cfg(not(target_arch = "wasm32"))]
    pub currency_balances: Option<Vec<safe_cex_engine::model::CurrencyBalance>>,
    /// The frame status section's loaded flags; `None` until one arrives.
    pub loaded: Option<Loaded>,
    /// The engine's `Store::orders_stale_symbols`: empty while `loaded.orders_stale` means the
    /// whole account. Only the native server's Auto SL resident reads it (TEAL-992).
    #[cfg(not(target_arch = "wasm32"))]
    pub orders_stale_symbols: Vec<Box<str>>,
    /// Account-wide order read coverage, on the engine's wall clock.
    pub account_orders_read_at: Option<f64>,
    /// The engine's `Store::exchange_time`. Only a grid's stops use it.
    #[cfg(not(target_arch = "wasm32"))]
    pub exchange_time: safe_cex_engine::model::ExchangeTime,
    /// The causal order reads `orders` hold the cover of (`Store::orders_read_covers`).
    #[cfg(not(target_arch = "wasm32"))]
    pub orders_read_covers: Vec<safe_cex_engine::model::OrdersReadCover>,
    /// Native instrument labels by symbol (TS `market.info` classification),
    /// for the TradFi placement guard. `None` until the venue sends the
    /// section; a symbol absent from a present map has no labels.
    pub instrument_classifications: Option<HashMap<String, InstrumentClassification>>,
    /// The venue's minimum order per market symbol, for limit and market orders:
    /// `limits.amount.min` alone mixes units on contract venues (OKX, BloFin, MEXC).
    pub order_minimums: HashMap<String, OrderMinimums>,
    /// Symbols whose derivative terms name a call or a put (engine
    /// `Store::is_option_market`). Only the option families (`product-semantics`)
    /// carry it, so no other venue's wasm links the option code (TEAL-426).
    #[cfg(feature = "product-semantics")]
    pub option_symbols: HashSet<String>,
    /// Symbols whose price may be old because nothing streams them
    /// (engine `Venue::stale_tickers`).
    #[cfg(feature = "ticker-interest")]
    pub stale_tickers: HashSet<String>,
    /// How far `projection` has read the engine store into this copy.
    pub engine_read: Option<EngineRead>,
}

/// TEAL-426 (Sam, 2026-12-09): chase, TWAP and scaled orders refuse option
/// symbols. `algo` names it as users read it ("Chase", "TWAP"). A host that
/// settles a receipt on it compares the whole text for the requested symbol.
#[cfg(feature = "product-semantics")]
pub fn option_refusal(algo: &str, symbol: &str) -> String {
    format!(
        "{algo} isn’t available for options: {symbol} is an option market. Place a limit order instead."
    )
}

/// The private socket's health as the TS `store.socketHealth` reports it.
/// All false until the port learns otherwise; absent telemetry is not failure.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PrivateSocketHealth {
    /// The socket delivered at least one message.
    pub initialized: bool,
    pub healthy: bool,
    /// Reconnects stopped after repeated failures.
    pub reconnect_paused: bool,
}

/// What the connections that bring the account's prices say about the stored ones.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PriceState {
    /// All are up; a price from before `since` came over a connection that has ended.
    Up { since: f64 },
    /// Some connection is gone or silent.
    Down,
}

/// Asked at the moment of use: a connection drops without any change that would reach this store.
/// None: nobody watches them.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Default)]
pub struct PriceLink(Option<std::sync::Arc<dyn Fn() -> PriceState + Send + Sync>>);

#[cfg(not(target_arch = "wasm32"))]
impl PriceLink {
    pub fn new(state: impl Fn() -> PriceState + Send + Sync + 'static) -> Self {
        Self(Some(std::sync::Arc::new(state)))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for PriceLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PriceLink")
    }
}

impl AlgoStore {
    pub fn order(&self, id: &str) -> Option<&Order> {
        self.orders.iter().find(|order| order.id == id)
    }

    /// The order list is stale for the whole account, not only for `orders_stale_symbols`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn orders_stale_everywhere(&self) -> bool {
        self.loaded.is_some_and(|loaded| loaded.orders_stale)
            && self.orders_stale_symbols.is_empty()
    }

    /// The account's orders or positions may miss changes, and an order on `symbol` could open
    /// something: a Spot sell only closes, and a reduce-only order is its caller's to let through.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn opens_without_updates(&self, symbol: &str, sells: bool) -> bool {
        let stale = self.orders_stale_everywhere()
            || self.loaded.is_some_and(|loaded| loaded.positions_stale);
        stale && self.can_open(symbol, sells)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn can_open(&self, symbol: &str, sells: bool) -> bool {
        let spot = |market: &Market| market.is_spot == Some(true);
        !(sells && self.markets.get(symbol).is_some_and(spot))
    }

    /// `symbol` has no current price (TEAL-1577): it never had one, its price is from before the
    /// connections now up, or one of them is down and the price was not reported lately. While
    /// they stay up a price that stands still is a quiet market, not an old price.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn price_is_old(&self, symbol: &str) -> bool {
        let Some(state) = &self.price_link.0 else {
            return false;
        };
        let quoted = self.quoted_at.get(symbol).copied();
        let Some(quoted) = quoted.filter(|at| at.is_finite()) else {
            return true;
        };
        match state() {
            PriceState::Up { since } => quoted < since,
            PriceState::Down => {
                // A price from the future proves nothing recent.
                !(0.0..=FRESH_TICKER_MS).contains(&(crate::executor::now_ms() - quoted))
            }
        }
    }

    /// An order on `symbol` priced from the stored quote could open something at an old price.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn opens_on_old_price(&self, symbol: &str, sells: bool) -> bool {
        // An unlisted market is refused by name, not waited for.
        self.markets.contains_key(symbol)
            && self.can_open(symbol, sells)
            && self.price_is_old(symbol)
    }

    /// Whether the order list may miss an order on `symbol`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn orders_stale_for(&self, symbol: &str) -> bool {
        self.loaded.is_some_and(|loaded| loaded.orders_stale)
            && (self.orders_stale_symbols.is_empty()
                || self
                    .orders_stale_symbols
                    .iter()
                    .any(|stale| **stale == *symbol))
    }

    /// The engine's `Store::positions_complete_except`; the wasm hosts' store carries none.
    pub fn positions_except(&self) -> &[Box<str>] {
        #[cfg(not(target_arch = "wasm32"))]
        return &self.positions_except;
        #[cfg(target_arch = "wasm32")]
        &[]
    }

    /// The engine's `Store::positions_complete_for`: whether `symbol` with no row holds no position.
    /// `loaded.positions_stale` still says whether the list is current.
    pub fn positions_complete_for(&self, symbol: &str) -> bool {
        self.loaded.is_some_and(|loaded| {
            let (complete, except) = (loaded.positions_complete, self.positions_except());
            loaded.positions && positions_cover(complete, except, self.markets.get(symbol))
        })
    }

    /// The stored price may be old: read it again (`AlgoCx::fresh_price`) before trading on it.
    pub fn is_stale(&self, _symbol: &str) -> bool {
        #[cfg(feature = "ticker-interest")]
        return self.stale_tickers.contains(_symbol);
        #[cfg(not(feature = "ticker-interest"))]
        false
    }

    pub fn any_stale(&self) -> bool {
        #[cfg(feature = "ticker-interest")]
        return !self.stale_tickers.is_empty();
        #[cfg(not(feature = "ticker-interest"))]
        false
    }

    /// The symbol is an option market: nuke, chase and TWAP treat it differently.
    #[cfg(feature = "product-semantics")]
    pub fn is_option(&self, symbol: &str) -> bool {
        self.option_symbols.contains(symbol)
    }
}

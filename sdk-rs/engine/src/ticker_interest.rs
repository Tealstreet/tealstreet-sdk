//! Which non-option tickers a venue streams (TEAL-943). A Bybit account lists about 950
//! linear markets, some 12 MB a minute of ticker deltas, whether or not anything reads
//! them. The host names what it reads with `SetTickerInterest`; until it does, every
//! ticker streams.
use crate::Store;
use crate::model::OrderStatus;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TickerInterest {
    /// Every listed market: something that lists them all is open, or no host ever said.
    #[default]
    All,
    /// These symbols, beside everything the account itself needs priced.
    Symbols(Vec<String>),
}

/// Symbols the account cannot go without a live price on, whatever the host reads:
/// open positions and live orders. A row may repeat.
pub fn account_symbols(store: &Store) -> impl Iterator<Item = &str> {
    let held = store
        .positions()
        .iter()
        .filter(|position| position.contracts != 0.0)
        .map(|position| position.symbol.as_str());
    // A filled or cancelled row can linger in the store; only a live order works.
    let working = store
        .orders()
        .iter()
        .filter(|order| !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled))
        .map(|order| order.symbol.as_str());
    held.chain(working)
}

//! Option tickers stream by interest (TEAL-429). A Bybit chain lists about 1,000
//! options per underlying, so the option feed carries only held and working options,
//! options with an open book, candles or trades (the ticket), and the options the
//! host named with `SetTickerSymbols` (the chain rows on screen). Every other option
//! is fetched by `FetchOptionChain`, never streamed. Linear, inverse and spot ticker
//! topics never read the requested set.
use crate::{BybitLinear, Category, Pending};
use safe_cex_engine::Cx;
use safe_cex_engine::model::ProductKind;
use safe_cex_engine::option_interest::streamed_options;

impl BybitLinear {
    /// The option feed's ticker topics, from the store and the requested set.
    pub(crate) fn option_ticker_topics(&self, cx: &Cx<'_, Pending>) -> Vec<String> {
        let in_use = self
            .books
            .keys()
            .chain(self.candles.keys().map(|(symbol, _)| symbol))
            .chain(self.trade_subscribers.keys())
            .map(String::as_str);
        let requested = self.option_requests.iter().map(String::as_str);
        streamed_options(cx.store, requested.chain(in_use), |symbol| {
            self.derivatives
                .get(symbol)
                .is_some_and(|product| product.kind != ProductKind::Future)
        })
        .into_iter()
        .map(|symbol| format!("tickers.{symbol}"))
        .collect()
    }

    pub(crate) fn set_option_requests(&mut self, cx: &mut Cx<'_, Pending>, symbols: Vec<String>) {
        self.option_requests = symbols;
        self.sync_option_streams(cx);
    }

    /// Resyncs the option feed once its streamed set moved: a view changed, or an
    /// option position or order opened or closed.
    pub(crate) fn sync_option_streams(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.category_enabled(Category::Option) {
            return;
        }
        let topics = self.option_ticker_topics(cx);
        if topics == self.option_streams {
            return;
        }
        self.option_streams = topics;
        let category = self.category;
        self.select_category(Category::Option);
        self.sync_public_interests(cx);
        self.select_category(category);
    }
}

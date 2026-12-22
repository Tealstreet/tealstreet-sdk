//! A trigger's side is read off the current price. Under a named ticker interest that
//! price may not be streaming, so it is read before the order is planned.
use super::{
    BybitLinear, CALL_TIMEOUT_MS, Command, CommandId, Cx, Method, Ordinary, Pending, Query, Stage,
    VenueError, not_sent,
};
use crate::trading::trigger_by;
use crate::wire::TickerRow;
use safe_cex_engine::model::{OrderType, PlaceOrderOpts, StopTriggerType};
use safe_cex_engine::protective_amend::{FRESH_TICKER_MS, fresh_reference};
use safe_cex_engine::request_context::plan::{CallTerms, RetryWindow};
use safe_cex_engine::request_context::{Operation, Policy, RetryPolicy};
use safe_cex_engine::{ErrorKind, Response};

/// One symbol's prices as an order's own read answered them.
pub(crate) struct PriceRead {
    symbol: String,
    last: f64,
    mark: f64,
    index: f64,
    at: f64,
}

impl PriceRead {
    fn price(&self, reference: StopTriggerType) -> f64 {
        match reference {
            StopTriggerType::LastPrice => self.last,
            StopTriggerType::MarkPrice => self.mark,
            StopTriggerType::IndexPrice => self.index,
        }
    }
}

/// The price an order's side or distance is computed from, if it uses one.
pub(crate) fn reference(order: &PlaceOrderOpts) -> Option<StopTriggerType> {
    if order.kind == OrderType::TrailingStopLoss {
        return Some(StopTriggerType::LastPrice);
    }
    Some(match trigger_by(order)? {
        "MarkPrice" => StopTriggerType::MarkPrice,
        "IndexPrice" => StopTriggerType::IndexPrice,
        _ => StopTriggerType::LastPrice,
    })
}

fn unread(symbol: &str) -> VenueError {
    not_sent(format!(
        "Couldn't read the current {symbol} price from Bybit, so the order wasn't sent. Try again."
    ))
}

impl BybitLinear {
    /// The first placed symbol whose needed price is neither live nor just read. A stop
    /// closing the whole position names its trigger without comparing it to a price.
    fn unpriced_symbol(&self, cx: &Cx<'_, Pending>, entry: &Ordinary) -> Option<String> {
        if !self.tickers_narrowed() || self.variant.is_spot() {
            return None;
        }
        let Command::PlaceOrders { orders, .. } = &entry.command else {
            return None;
        };
        orders
            .iter()
            .find(|order| {
                let position_stop =
                    matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
                        && self.full_position_opposite(cx, order) != Ok(false);
                !position_stop
                    && reference(order).is_some_and(|reference| {
                        fresh_reference(cx.store, &order.symbol, reference, cx.now).is_none()
                            && self.price_read(cx, &order.symbol).is_none()
                    })
            })
            .map(|order| order.symbol.clone())
    }

    /// Reads one missing price; `None` when every price this command needs is known.
    pub(super) fn prepare_price(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        entry: &Ordinary,
    ) -> Result<Option<Stage>, VenueError> {
        let Some(symbol) = self.unpriced_symbol(cx, entry) else {
            return Ok(None);
        };
        // Its read went stale while the batch's other prices were read.
        if entry.priced.contains(&symbol) {
            return Err(unread(&symbol));
        }
        self.select_category(self.category_for(&symbol));
        let context = cx
            .preflight_read_context(
                &entry.preflight,
                Policy {
                    operation: Operation::Read,
                    credential: entry.read_credential.clone(),
                    timeout_ms: CALL_TIMEOUT_MS,
                    pacing: None,
                    retry: RetryPolicy::Never,
                },
                CallTerms {
                    wait_ms: 0,
                    timeout_ms: CALL_TIMEOUT_MS,
                    attempts: 1,
                    retry_window: RetryWindow::FreshAttempt,
                },
            )
            .map_err(|_| unread(&symbol))?;
        let query = Query::new()
            .str("category", self.paths.category)
            .str("symbol", &symbol)
            .into_string();
        let path = "/v5/market/tickers";
        if !self.send_ordinary(cx, id, context.clone(), Method::Get, path, query) {
            return Err(unread(&symbol));
        }
        Ok(Some(Stage::Price { symbol, context }))
    }

    pub(super) fn on_price_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        mut entry: Ordinary,
        response: &Response<'_>,
    ) {
        let Stage::Price { symbol, context } = std::mem::replace(&mut entry.stage, Stage::Idle)
        else {
            return;
        };
        if cx
            .validate_preflight_delivery(&entry.preflight, &context)
            .is_err()
        {
            entry.stage = Stage::Price { symbol, context };
            self.park(id, entry);
            return;
        }
        if !self.apply_price(cx, &entry.command, &symbol, response)
            || cx
                .finish_preflight_call(&entry.preflight, &context)
                .is_err()
        {
            let error = unread(&symbol).kind(ErrorKind::Network);
            cx.command_error(id, error.message.clone());
            let _ = cx.fail_preflight(&entry.preflight, error);
            return;
        }
        entry.priced.push(symbol);
        self.park(id, entry);
        self.resume_ordinary(cx, id);
    }

    /// Keeps the read's last, mark and index prices. False when it lacks one the
    /// command compares its trigger against.
    fn apply_price(
        &mut self,
        cx: &Cx<'_, Pending>,
        command: &Command,
        symbol: &str,
        response: &Response<'_>,
    ) -> bool {
        if crate::venue_error(response).is_some() {
            return false;
        }
        let row = crate::account::raw_first_row(response.body);
        let row = row.as_deref().map(serde_json::from_str::<TickerRow>);
        let Some(Ok(row)) = row else {
            return false;
        };
        if row.symbol != symbol {
            return false;
        }
        let read = PriceRead {
            symbol: symbol.to_owned(),
            last: crate::float_of(&row.last_price),
            mark: crate::float_of(&row.mark_price),
            index: crate::float_of(&row.index_price),
            at: cx.now,
        };
        let Command::PlaceOrders { orders, .. } = command else {
            return false;
        };
        let answered = orders
            .iter()
            .filter(|order| order.symbol == symbol)
            .filter_map(reference)
            .all(|reference| {
                let price = read.price(reference);
                price.is_finite() && price > 0.0
            });
        if answered {
            let reads = &mut self.trading.price_reads;
            reads.retain(|known| known.symbol != symbol);
            reads.push(read);
        }
        answered
    }

    /// An order's own read of this symbol, while it is recent enough to trade on.
    fn price_read(&self, cx: &Cx<'_, Pending>, symbol: &str) -> Option<&PriceRead> {
        let mut reads = self.trading.price_reads.iter();
        reads.find(|read| read.symbol == symbol && cx.now - read.at <= FRESH_TICKER_MS)
    }

    /// The symbol's newest `reference` price: the stored one, unless a read for an
    /// order is newer. The read never enters the store, where a stream that omits
    /// unchanged fields could not correct it.
    pub(crate) fn current_price(
        &self,
        cx: &Cx<'_, Pending>,
        symbol: &str,
        reference: StopTriggerType,
    ) -> Option<f64> {
        let ticker = cx.store.ticker(symbol)?;
        let seen = cx.store.reference_seen_at(symbol, reference);
        let read = self.price_read(cx, symbol);
        if let Some(read) = read.filter(|read| seen.is_none_or(|seen| read.at > seen)) {
            return Some(read.price(reference));
        }
        Some(match reference {
            StopTriggerType::LastPrice => ticker.last,
            StopTriggerType::MarkPrice => ticker.mark,
            StopTriggerType::IndexPrice => ticker.index,
        })
    }
}

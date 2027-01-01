//! A trigger's side is read off the current price. Under a named ticker interest that
//! price may not be streaming, so it is read before the order is planned.
use super::{
    BybitLinear, CALL_TIMEOUT_MS, Command, CommandId, Cx, Method, Ordinary, Pending, Query, Stage,
    VenueError,
};
use crate::ticker_interest::{ticker_row, unread};
use crate::trading::trigger_by;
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
    /// A stream update since then is newer than what the read says.
    sent_at: f64,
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

    fn answers(&self, reference: StopTriggerType) -> bool {
        let price = self.price(reference);
        price.is_finite() && price > 0.0
    }
}

/// The price an order's side or distance is computed from, if it uses one.
pub(crate) fn reference(order: &PlaceOrderOpts) -> Option<StopTriggerType> {
    if order.kind == OrderType::TrailingStopLoss {
        return Some(StopTriggerType::LastPrice);
    }
    match trigger_by(order) {
        Some("MarkPrice") => Some(StopTriggerType::MarkPrice),
        Some("IndexPrice") => Some(StopTriggerType::IndexPrice),
        Some(_) => Some(StopTriggerType::LastPrice),
        // A limit or market order carrying a trigger gets its side the same way.
        None => order
            .trigger_price
            .filter(|price| *price != 0.0)
            .map(|_| StopTriggerType::LastPrice),
    }
}

impl BybitLinear {
    /// The prices a command compares or measures against. A stop closing the whole position
    /// names its trigger without comparing it to a price.
    fn references(
        &self,
        cx: &Cx<'_, Pending>,
        command: &Command,
    ) -> Vec<(String, StopTriggerType)> {
        match command {
            Command::PlaceOrders { orders, .. } => orders
                .iter()
                .filter(|order| {
                    !matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
                        || self.full_position_opposite(cx, order) == Ok(false)
                })
                .filter_map(|order| Some((order.symbol.clone(), reference(order)?)))
                .collect(),
            Command::AmendOrder { id, .. } => cx
                .store
                .order(id)
                .filter(|order| order.kind == OrderType::TrailingStopLoss)
                .map(|order| (order.symbol.clone(), StopTriggerType::LastPrice))
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The first symbol whose needed price is neither live nor just read.
    fn unpriced_symbol(&self, cx: &Cx<'_, Pending>, entry: &Ordinary) -> Option<String> {
        if !self.tickers_narrowed(cx.store) || self.variant.is_spot() {
            return None;
        }
        self.references(cx, &entry.command)
            .into_iter()
            .find(|(symbol, reference)| {
                fresh_reference(cx.store, symbol, *reference, cx.now).is_none()
                    && self.price_read(cx, symbol, *reference).is_none()
            })
            .map(|(symbol, _)| symbol)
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
        Ok(Some(Stage::Price {
            symbol,
            context,
            sent_at: cx.now,
        }))
    }

    pub(super) fn on_price_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        mut entry: Ordinary,
        response: &Response<'_>,
    ) {
        let Stage::Price {
            symbol,
            context,
            sent_at,
        } = std::mem::replace(&mut entry.stage, Stage::Idle)
        else {
            return;
        };
        if cx
            .validate_preflight_delivery(&entry.preflight, &context)
            .is_err()
        {
            entry.stage = Stage::Price {
                symbol,
                context,
                sent_at,
            };
            self.park(id, entry);
            return;
        }
        if !self.apply_price(cx, &entry.command, &symbol, sent_at, response)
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
        sent_at: f64,
        response: &Response<'_>,
    ) -> bool {
        let read = ticker_row(response, symbol, |row| PriceRead {
            symbol: symbol.to_owned(),
            last: crate::float_of(&row.last_price),
            mark: crate::float_of(&row.mark_price),
            index: crate::float_of(&row.index_price),
            sent_at,
            at: cx.now,
        });
        let Some(read) = read else {
            return false;
        };
        let answered = self
            .references(cx, command)
            .into_iter()
            .filter(|(named, _)| named == symbol)
            .all(|(_, reference)| read.answers(reference));
        if answered {
            let reads = &mut self.trading.price_reads;
            reads.retain(|known| known.symbol != symbol);
            reads.push(read);
        }
        answered
    }

    /// An order's own read of this price, while it is recent enough to trade on.
    fn price_read(
        &self,
        cx: &Cx<'_, Pending>,
        symbol: &str,
        reference: StopTriggerType,
    ) -> Option<&PriceRead> {
        let mut reads = self.trading.price_reads.iter();
        reads.find(|read| {
            read.symbol == symbol && cx.now - read.at <= FRESH_TICKER_MS && read.answers(reference)
        })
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
        let seen = cx.store.reference_seen_at(symbol, reference);
        let read = self.price_read(cx, symbol, reference);
        if let Some(read) = read.filter(|read| seen.is_none_or(|seen| read.sent_at > seen)) {
            return Some(read.price(reference));
        }
        let ticker = cx.store.ticker(symbol)?;
        Some(match reference {
            StopTriggerType::LastPrice => ticker.last,
            StopTriggerType::MarkPrice => ticker.mark,
            StopTriggerType::IndexPrice => ticker.index,
        })
    }
}

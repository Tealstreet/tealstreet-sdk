//! One genuine public MARK receipt before admitting a protective mutation.
use super::*;
use crate::account::rate_limited;
use crate::wire::Stats;
use safe_cex_engine::request_context::{Pacing, RetryEvidence};
use safe_cex_engine::{Level, Store, json::ArrayAt, log::code};

/// Nothing is sent to the venue before this read, so a failed one is read again.
const ATTEMPTS: u16 = 3;
/// The gap between two price reads, which spaces the retries.
const PACING: Pacing = Pacing {
    group: 1,
    minimum_gap_ms: 1_000.0,
};
/// What the venue registers: a read can only name a registered gap.
pub(crate) const PRICE_READ_PACING: [Pacing; 1] = [PACING];
/// No retry starts later than this after the first read: the trader is waiting.
const RETRY_WINDOW_MS: f64 = 4_000.0;

const REFUSED: &str = "the price read was refused";
const NO_PRICE: &str = "no mark price in the answer";

fn reply_code(response: &Response<'_>) -> Option<u32> {
    serde_json::from_str::<Reply>(response.body)
        .ok()
        .and_then(|r| r.code.as_ref().and_then(Number::integer))
        .and_then(|code| code.try_into().ok())
}

pub struct ReferenceRead {
    preflight: Preflight,
    context: Context,
    symbol: String,
    market: u32,
    quote: Option<(f64, f64)>,
    store_mark: Option<f64>,
    invalid: bool,
    attempt: u16,
    started_at: f64,
}
/// Why a price read proved nothing, and the HTTP status when an answer came back.
struct Failure {
    status: Option<u16>,
    /// Lighter's own refusal number.
    code: Option<u32>,
    reason: String,
}
impl Failure {
    fn text(&self) -> String {
        match self.status {
            Some(status) => format!("{}, HTTP {status}", self.reason),
            None => self.reason.clone(),
        }
    }
}
impl ReferenceRead {
    pub(crate) fn item(&mut self, cx: &Cx<'_, Pending>, item: &str) {
        if cx
            .validate_preflight_delivery(&self.preflight, &self.context)
            .is_err()
        {
            return;
        }
        match serde_json::from_str::<Stats<'_>>(item) {
            Ok(row) if row.market_id == Some(f64::from(self.market)) => {
                if self.quote.is_some() || (!row.symbol.is_empty() && row.symbol != self.symbol) {
                    self.invalid = true;
                }
                match row.mark_price.filter(|p| p.is_finite() && *p > 0.0) {
                    Some(mark) => {
                        self.quote = Some((mark, cx.now));
                        self.store_mark = cx.store.ticker(&self.symbol).map(|t| t.mark);
                    }
                    None => self.invalid = true,
                }
            }
            Ok(_) => {}
            Err(_) => self.invalid = true,
        }
    }
}

impl Lighter {
    pub(super) fn protective_needs_reference(
        &self,
        store: &Store,
        order: &Order,
        now: f64,
    ) -> bool {
        matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            && !self
                .protection
                .marks
                .get(&order.symbol)
                .is_some_and(|(_, at)| {
                    now.is_finite()
                        && now >= *at
                        && now - at <= 5_000.0
                        && store
                            .ticker(&order.symbol)
                            .is_some_and(|t| t.mark.is_finite() && t.mark > 0.0)
                })
    }

    pub(super) fn trade_reference_start(&mut self, cx: &mut Cx<'_, Pending>) {
        let owner = self.trading.active.as_ref().unwrap().preflight.clone();
        let context = match cx.preflight_public_read_context(
            &owner,
            Policy {
                operation: Operation::Read,
                credential: None,
                timeout_ms: 20_000,
                pacing: Some(PACING),
                retry: RetryPolicy::ReadFailure,
            },
            safe_cex_engine::request_context::plan::CallTerms {
                wait_ms: 0,
                timeout_ms: 20_000,
                attempts: ATTEMPTS,
                retry_window: safe_cex_engine::request_context::plan::RetryWindow::FreshAttempt,
            },
        ) {
            Ok(context) => context,
            Err(error) => {
                self.trade_finish(cx, error.venue_error().outcome(Outcome::NotSent));
                return;
            }
        };
        let job = self
            .trading
            .active
            .as_mut()
            .expect("active protective preflight");
        job.reference_checked = true;
        job.live = Some(context.clone());
        let edit = job.protection.as_ref().expect("protective reference");
        let read = ReferenceRead {
            preflight: job.preflight.clone(),
            context: context.clone(),
            symbol: edit.replacement.symbol.clone(),
            market: edit.original.native.market_id,
            quote: None,
            store_mark: None,
            invalid: false,
            attempt: 1,
            started_at: self.price_read_start(cx.now),
        };
        self.reference_send(cx, read);
    }

    /// The earliest a price read asked for now can go out.
    fn price_read_start(&self, now: f64) -> f64 {
        self.trading
            .price_read_at
            .map_or(now, |last| now.max(last + PACING.minimum_gap_ms))
    }

    fn reference_send(&mut self, cx: &mut Cx<'_, Pending>, read: ReferenceRead) {
        self.trading.price_read_at = Some(self.price_read_start(cx.now));
        self.trading.inflight = true;
        match cx.request_managed(
            read.context.clone(),
            None,
            Method::Get,
            format!(
                "{}/api/v1/orderBookDetails?market_id={}",
                self.host(),
                read.market
            ),
            None,
            Pending::Trade(Request::Reference(Box::new(read))),
        ) {
            Ok(id) => cx.stream_response(
                id,
                ArrayAt::Envelope(&[
                    &["order_book_details"],
                    &["data", "order_book_details"],
                    &["result", "order_book_details"],
                ]),
            ),
            Err((_, error)) => {
                self.trading.inflight = false;
                self.trade_finish(cx, error.venue_error().outcome(Outcome::NotSent));
            }
        }
    }

    fn reference_active(&self, read: &ReferenceRead) -> bool {
        self.trading.active.as_ref().is_some_and(|job| {
            job.preflight.owner() == read.preflight.owner()
                && job.live.as_ref() == Some(&read.context)
        })
    }

    /// The read ended without an answer.
    pub(super) fn trade_reference_rejected(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: ReferenceRead,
        error: VenueError,
    ) {
        let failure = Failure {
            status: None,
            code: None,
            reason: error.message,
        };
        self.reference_failed(cx, read, failure);
    }

    /// An answer without the price list, such as an error sent with HTTP 200.
    pub(crate) fn trade_reference_unlisted(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: ReferenceRead,
        response: &Response<'_>,
    ) {
        let code = reply_code(response).filter(|code| *code != 200);
        let failure = Failure {
            status: Some(response.status),
            code,
            reason: if code.is_some() { REFUSED } else { NO_PRICE }.into(),
        };
        self.reference_failed(cx, read, failure);
    }

    /// Read again while attempts and time allow, else refuse the edit. Each failure is logged.
    fn reference_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut read: ReferenceRead,
        failure: Failure,
    ) {
        if !self.reference_active(&read) {
            return;
        }
        let mut fields = vec![
            ("reason", failure.reason.clone().into()),
            ("attempt", u32::from(read.attempt).into()),
        ];
        if let Some(status) = failure.status {
            fields.push(("status", status.into()));
        }
        if let Some(code) = failure.code {
            fields.push(("venue_code", code.into()));
        }
        cx.event(
            Level::Warn,
            code::REQUEST_FAILED,
            format!("Lighter mark price read failed: {}", failure.text()),
            fields,
        );
        // Another read would only add to a rate limit.
        if !failure
            .status
            .is_some_and(|status| rate_limited(status, failure.code))
            && self.price_read_start(cx.now) - read.started_at <= RETRY_WINDOW_MS
            && let Ok(context) = cx.preflight_retry_context(
                &read.preflight,
                &read.context,
                RetryEvidence::ReadFailure,
            )
        {
            read.context = context;
            read.quote = None;
            read.store_mark = None;
            read.invalid = false;
            read.attempt += 1;
            self.reference_send(cx, read);
            return;
        }
        self.trading.inflight = false;
        self.trade_finish(
            cx,
            safe_cex_engine::protective_amend::refused(Some(format!(
                "Lighter stop not changed: reference stale ({}). Refresh and check your open orders before editing it.",
                failure.text()
            ))),
        );
    }

    pub(super) fn trade_reference_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: ReferenceRead,
        response: Response<'_>,
    ) {
        if !self.reference_active(&read)
            || cx
                .validate_preflight_delivery(&read.preflight, &read.context)
                .is_err()
        {
            return;
        }
        if let Err(error) = self.protective_account_veto() {
            self.trading.inflight = false;
            self.trade_finish(cx, error);
            return;
        }
        let code = reply_code(&response);
        let accepted = (200..300).contains(&response.status) && code == Some(200);
        let quote = match read.quote {
            _ if !accepted => Err(REFUSED),
            _ if read.invalid => Err("invalid mark price"),
            None => Err(NO_PRICE),
            Some((_, at)) if !(0.0..=5_000.0).contains(&(cx.now - at)) => {
                Err("the mark price came too late")
            }
            Some(quote) => Ok(quote),
        };
        let (mark, at) = match quote {
            Ok(quote) => quote,
            Err(reason) => {
                let failure = Failure {
                    status: Some(response.status),
                    code: code.filter(|code| *code != 200),
                    reason: reason.into(),
                };
                self.reference_failed(cx, read, failure);
                return;
            }
        };
        let replacement = self
            .trading
            .active
            .as_ref()
            .unwrap()
            .protection
            .as_ref()
            .unwrap()
            .replacement
            .clone();
        let newer_native = self
            .protection
            .marks
            .get(&read.symbol)
            .is_some_and(|(_, current_at)| *current_at > at);
        if !newer_native {
            // A mark stored after the row is newer: keep it, and let the final check
            // require the trigger to be safe against it as well as the receipt.
            let current = cx.store.ticker(&read.symbol).map(|t| t.mark);
            if current == read.store_mark || current == Some(mark) {
                cx.store.update_ticker(&read.symbol, |t| t.mark = mark);
            }
            self.observe_mark(&read.symbol, Some(mark), at);
        }
        if let Err(error) = self.protective_reference(cx.store, &replacement, cx.now) {
            self.trading.inflight = false;
            self.trade_finish(cx, error);
            return;
        }
        if let Err(error) = cx.finish_preflight_call(&read.preflight, &read.context) {
            self.trade_reference_rejected(cx, read, error.venue_error());
            return;
        }
        self.trading.active.as_mut().unwrap().live = None;
        self.trading.inflight = false;
        self.trade_kick(cx);
    }
}

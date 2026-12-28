//! Fill re-derivation after an abnormal end (REALTIME_EVENTS_v1 §10.4). The hub
//! sends `replay` for a window an ended epoch could not report; the account's
//! algo host reads the venue's fills for it through the same typed read as
//! `fetchHistoricalFills`, and each execution becomes one `fill` marked
//! `replayed`, keyed by order and execution under the replay prefix (§6.4).
use crate::accounts::Registry;
use crate::state::Log;
use safe_cex_engine::engine::{Command, CommandId, Query};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use tealstreet_events::v1::{
    AccountBody, FillT0, FillT1, FillVerb, LinkReplay, OrderSide, T1, replayed_fill_key,
};

/// Venues whose one account-wide fills read covers every symbol in a bounded
/// window (§10.4's list). The rest answer a no-symbol read with `[]` (OKX,
/// Binance, BloFin, Paradex, BingX, AsterDEX, ApeX, Bitunix, KuCoin spot) or
/// refuse it (MEXC, Phemex, Bitrue, Binance options), so a replay reads nothing.
/// Bybit's read leaves spot out, Lighter covers perps only, and Kraken and
/// Lighter walk back from now, so a busy account can hit their page caps.
pub(crate) const REPLAY_VENUES: &[&str] = &[
    "backpack",
    "bitget",
    "bitgetinverse",
    "bitgetusdc",
    "bybit",
    "bybitdemo",
    "bybitinverse",
    "bybitspot",
    "coinbase",
    "coinbasespot",
    "cryptocom",
    "derive",
    "grvt",
    "hyperliquid",
    "hyrotrader",
    "kraken",
    "kucoin",
    "lighter",
    "lighter-robinhood",
    "woo",
];

/// Replay requests waiting for the router; the hub sends one per abnormal end.
pub(crate) const MAX_PENDING_REPLAYS: usize = 256;

/// Replays the link read and the router has not delivered yet.
#[derive(Default)]
pub(crate) struct Requests {
    pending: Mutex<Vec<LinkReplay>>,
    wake: tokio::sync::Notify,
}

impl Requests {
    /// Queued for the router; a repeat of a waiting one, or one past the cap, is dropped.
    pub(crate) fn request(&self, replay: LinkReplay) {
        let mut pending = self.pending.lock().unwrap();
        if pending.contains(&replay) {
            return;
        }
        if pending.len() >= MAX_PENDING_REPLAYS {
            Log::warn("event link: replay dropped, too many waiting");
            return;
        }
        pending.push(replay);
        drop(pending);
        self.wake.notify_one();
    }

    fn take(&self) -> Vec<LinkReplay> {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }
}

/// Hands each replay to the algo host of the DELEGATED resident it names, if
/// this box still runs one under the owner's lease; otherwise it is dropped.
pub(crate) async fn route(registry: Arc<Registry>, requests: Arc<super::Outbox>) {
    loop {
        requests.replays.wake.notified().await;
        for replay in requests.replays.take() {
            if !deliver(&registry, &replay) {
                Log::info("event link: replay for an account this box does not run dropped");
            }
        }
    }
}

fn deliver(registry: &Registry, replay: &LinkReplay) -> bool {
    if super::lease_custody(&registry.router_leases, &replay.owner).is_none() {
        return false;
    }
    registry
        .event_link_accounts(&replay.owner)
        .into_iter()
        .filter(|account| super::delegated_resident(account))
        .find(|account| account.notify_scope().account_digest == replay.account)
        .and_then(|account| account.algos.clone())
        .is_some_and(|algos| {
            algos
                .send(crate::algos::AlgoInput::ReplayFills {
                    from_ms: replay.from_ms,
                    to_ms: replay.to_ms,
                })
                .is_ok()
        })
}

/// Replayed fills one window sends, oldest first; the rest are dropped and logged.
pub(crate) const MAX_REPLAYED_FILLS: usize = 100;

pub(crate) fn replays(venue: &str) -> bool {
    REPLAY_VENUES.contains(&venue)
}

/// The typed read `fetchHistoricalFills({from, to})` sends, in milliseconds:
/// every `FillHistoryTime` keeps a millisecond bound as it is.
pub(crate) fn query(command: CommandId, from_ms: u64, to_ms: u64) -> Command {
    Command::Query {
        command,
        query: Query::Fills {
            symbol: None,
            order_id: None,
            from_ms: Some(from_ms as f64),
            to_ms: Some(to_ms as f64),
            limit: None,
        },
    }
}

/// One execution, as the fills read answers (`Execution`, timestamp in seconds).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Execution {
    id: Option<String>,
    timestamp: f64,
    symbol: String,
    order_id: Option<String>,
    price: f64,
    qty: f64,
    side: OrderSide,
    commission: Option<f64>,
    realized_pnl: Option<f64>,
}

/// A venue execution inside the replay window.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReplayedFill {
    pub symbol: String,
    /// The venue's order id: the live fill's order key (AGT-196's `fillKey`).
    pub order_id: String,
    pub execution_id: String,
    /// The venue's time (ms), the event's `occurredAt`.
    pub occurred_at: u64,
    pub side: OrderSide,
    pub qty: f64,
    pub price: f64,
    pub fee: Option<f64>,
    pub realized_pnl: Option<f64>,
}

/// What a fills read could not cover (the engine's `history.incomplete`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Gap {
    pub reason: &'static str,
    /// A later read may cover it: a page failed or the request budget refused it.
    /// A stalled cursor, a page cap or a retention limit would only end the same way.
    pub may_fill: bool,
}

impl Gap {
    pub(crate) fn from_fields(fields: &serde_json::Value) -> Self {
        use safe_cex_engine::history::IncompleteReason;
        let reason = crate::session::history_completeness::known_reason(fields);
        let refused = fields["requestBudgetRefused"] == true;
        Self {
            reason: reason.unwrap_or("unknown"),
            may_fill: refused || reason == Some(IncompleteReason::LaterPageFailed.code()),
        }
    }
}

/// The fills one window has sent, so reading it again sends only what is new.
#[derive(Default)]
pub(crate) struct Sent(std::collections::HashSet<(String, String)>);

impl Sent {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// The fills to send now, at most `MAX_REPLAYED_FILLS` for the whole
    /// window, and how many past that were dropped.
    pub(crate) fn admit(&mut self, mut fills: Vec<ReplayedFill>) -> (Vec<ReplayedFill>, usize) {
        let key = |fill: &ReplayedFill| (fill.order_id.clone(), fill.execution_id.clone());
        fills.retain(|fill| !self.0.contains(&key(fill)));
        let room = MAX_REPLAYED_FILLS.saturating_sub(self.0.len());
        let dropped = fills.len().saturating_sub(room);
        fills.truncate(room);
        self.0.extend(fills.iter().map(key));
        (fills, dropped)
    }
}

/// The executions in `from_ms..=to_ms`, oldest first. A venue may
/// ignore a bound, so the window is applied here too. An execution without
/// its order id cannot carry the AGT-196 claim, so it is not replayed.
pub(crate) fn parse(
    result: &str,
    from_ms: u64,
    to_ms: u64,
) -> Result<Vec<ReplayedFill>, serde_json::Error> {
    let rows: Vec<Execution> = serde_json::from_str(result)?;
    let mut fills: Vec<ReplayedFill> = rows
        .into_iter()
        .filter_map(|row| {
            let at = row.timestamp * 1000.0;
            if !at.is_finite() || at < from_ms as f64 || at > to_ms as f64 {
                return None;
            }
            let order_id = row.order_id.filter(|id| !id.is_empty())?;
            let occurred_at = at.round() as u64;
            let execution_id = row
                .id
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("{occurred_at}:{}:{}", row.price, row.qty));
            Some(ReplayedFill {
                symbol: row.symbol,
                order_id,
                execution_id,
                occurred_at,
                side: row.side,
                qty: row.qty,
                price: row.price,
                fee: row.commission,
                realized_pnl: row.realized_pnl,
            })
        })
        .collect();
    fills.sort_by(|a, b| {
        (a.occurred_at, &a.order_id, &a.execution_id).cmp(&(
            b.occurred_at,
            &b.order_id,
            &b.execution_id,
        ))
    });
    fills.dedup_by(|a, b| a.order_id == b.order_id && a.execution_id == b.execution_id);
    Ok(fills)
}

impl ReplayedFill {
    /// The event's `event_id` key (§6.4).
    pub(crate) fn natural_key(&self) -> String {
        replayed_fill_key(&self.symbol, &self.order_id, &self.execution_id)
    }

    /// One execution is never proof its order is done, so a replayed fill
    /// reads `partiallyFilled`, as a live fill without that proof does.
    pub(crate) fn body(&self, symbol: String, fill_key: String, placed_here: bool) -> AccountBody {
        AccountBody::Fill {
            t0: FillT0 {
                symbol,
                side: self.side,
                verb: FillVerb::PartiallyFilled,
                algo: None,
                fill_key,
                placed_here,
            },
            t1: T1::Present(FillT1 {
                quantity: Some(self.qty),
                average_price: Some(self.price),
                fee: self.fee,
                realized_pnl: self.realized_pnl,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FROM: u64 = 1_700_000_000_000;
    const TO: u64 = 1_700_000_600_000;

    fn row(id: &str, order: &str, seconds: f64) -> serde_json::Value {
        serde_json::json!({"id":id,"timestamp":seconds,"symbol":"BTCUSDT","orderId":order,
            "price":100.5,"qty":0.25,"side":"buy","commission":0.01,"realizedPnl":-1.5,
            "maker":false})
    }

    fn request(from_ms: u64) -> LinkReplay {
        LinkReplay {
            owner: "disrupt:auth0|u1".into(),
            account: "a".repeat(64),
            from_ms,
            to_ms: from_ms + 1,
        }
    }

    #[test]
    fn replay_requests_wait_once_each_up_to_the_cap() {
        let requests = Requests::default();
        requests.request(request(1));
        requests.request(request(1));
        requests.request(request(2));
        assert!(requests.take() == [request(1), request(2)]);
        assert!(requests.take().is_empty());
        for n in 0..MAX_PENDING_REPLAYS as u64 + 3 {
            requests.request(request(n));
        }
        assert_eq!(requests.take().len(), MAX_PENDING_REPLAYS);
    }

    #[test]
    fn a_replay_frame_read_off_the_link_waits_for_the_router() {
        let outbox = super::super::Outbox::new("exchange-01");
        let frame = serde_json::json!({"type":"replay","owner":"disrupt:auth0|u1",
            "account":"a".repeat(64),"fromMs":5,"toMs":6});
        let mut leases = super::super::Leases::default();
        super::super::receive(
            &frame.to_string(),
            tokio::time::Instant::now(),
            &mut leases,
            &outbox,
        );
        assert!(outbox.replays.take() == [request(5)]);
        let invalid = serde_json::json!({"type":"replay","owner":"disrupt:auth0|u1",
            "account":"a".repeat(64),"fromMs":6,"toMs":6});
        super::super::receive(
            &invalid.to_string(),
            tokio::time::Instant::now(),
            &mut leases,
            &outbox,
        );
        assert!(
            outbox.replays.take().is_empty(),
            "an empty window is dropped at receipt"
        );
    }

    #[test]
    fn replay_venues_are_the_account_wide_fill_readers() {
        assert!(replays("bybit") && replays("hyperliquid") && replays("lighter-robinhood"));
        assert!(!replays("okx") && !replays("binance") && !replays("mexc"));
        let mut sorted = REPLAY_VENUES.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted, REPLAY_VENUES, "sorted, no duplicates");
    }

    #[test]
    fn replay_query_is_one_account_wide_bounded_fills_read() {
        let Command::Query { command, query } = query(7, FROM, TO) else {
            panic!("a fills query");
        };
        assert_eq!(command, 7);
        assert_eq!(
            query,
            Query::Fills {
                symbol: None,
                order_id: None,
                from_ms: Some(FROM as f64),
                to_ms: Some(TO as f64),
                limit: None,
            }
        );
    }

    #[test]
    fn replay_parse_keeps_the_window_oldest_first_once() {
        let at = |ms: u64| ms as f64 / 1000.0;
        let rows = serde_json::json!([
            row("e3", "o2", at(FROM + 3_000)),
            row("e1", "o1", at(FROM)),
            row("late", "o1", at(TO + 1)),
            row("early", "o1", at(FROM - 1)),
            row("e2", "o1", at(TO)),
            row("e1", "o1", at(FROM)),
            {"id":"orphan","timestamp":at(FROM + 1),"symbol":"BTCUSDT","price":1.0,"qty":1.0,"side":"sell"},
        ]);
        let fills = parse(&rows.to_string(), FROM, TO).unwrap();
        let ids: Vec<_> = fills.iter().map(|f| f.execution_id.as_str()).collect();
        assert_eq!(ids, ["e1", "e3", "e2"]);
        assert_eq!(fills[0].occurred_at, FROM);
        assert_eq!(fills[0].side, OrderSide::Buy);
        assert_eq!(fills[0].fee, Some(0.01));
        assert_eq!(fills[0].realized_pnl, Some(-1.5));
    }

    #[test]
    fn replay_parse_names_an_execution_without_its_own_id() {
        let rows = serde_json::json!([
            {"timestamp":FROM as f64 / 1000.0,"symbol":"ETHUSDT","orderId":"o9","price":2.0,"qty":3.0,"side":"sell"},
        ]);
        let fills = parse(&rows.to_string(), FROM, TO).unwrap();
        assert_eq!(fills[0].execution_id, format!("{FROM}:2:3"));
        assert_eq!(fills[0].fee, None);
    }

    #[test]
    fn a_window_sends_its_oldest_fills_once_up_to_the_cap() {
        let rows: Vec<_> = (0..MAX_REPLAYED_FILLS as u64 + 5)
            .map(|n| row(&format!("e{n:03}"), "o1", (FROM + n) as f64 / 1000.0))
            .collect();
        let all = parse(&serde_json::Value::from(rows).to_string(), FROM, TO).unwrap();
        let mut sent = Sent::default();
        let (first, dropped) = sent.admit(all[2..4].to_vec());
        assert_eq!((first.len(), dropped), (2, 0));
        let (rest, dropped) = sent.admit(all);
        assert_eq!((rest.len(), dropped), (MAX_REPLAYED_FILLS - 2, 5));
        let ids: Vec<_> = rest[..3].iter().map(|f| f.execution_id.as_str()).collect();
        assert_eq!(ids, ["e000", "e001", "e004"], "never one already sent");
        assert_eq!(sent.len(), MAX_REPLAYED_FILLS);
    }

    #[test]
    fn only_a_gap_a_later_read_may_cover_is_worth_reading_again() {
        let gap = |fields| Gap::from_fields(&fields);
        for (fields, reason, may_fill) in [
            (
                serde_json::json!({"reason":"laterPageFailed"}),
                "laterPageFailed",
                true,
            ),
            (
                serde_json::json!({"reason":"coverageGap","requestBudgetRefused":true}),
                "coverageGap",
                true,
            ),
            (
                serde_json::json!({"reason":"cursorStalled"}),
                "cursorStalled",
                false,
            ),
            (
                serde_json::json!({"reason":"pageBudget"}),
                "pageBudget",
                false,
            ),
            (
                serde_json::json!({"reason":"retentionLimit"}),
                "retentionLimit",
                false,
            ),
            (serde_json::json!({"reason":"new words"}), "unknown", false),
        ] {
            assert_eq!(gap(fields), Gap { reason, may_fill });
        }
    }

    #[test]
    fn replay_parse_refuses_a_result_that_is_not_a_fill_list() {
        assert!(parse(r#"{"rows":[]}"#, FROM, TO).is_err());
    }

    #[test]
    fn replayed_fill_body_is_a_partial_fill_with_its_amounts() {
        let fills = parse(
            &serde_json::json!([row("e1", "o1", FROM as f64 / 1000.0)]).to_string(),
            FROM,
            TO,
        )
        .unwrap();
        let fill = &fills[0];
        assert_eq!(fill.natural_key(), replayed_fill_key("BTCUSDT", "o1", "e1"));
        let AccountBody::Fill { t0, t1 } = fill.body("BTCUSDT".into(), "k".repeat(64), true) else {
            panic!("a fill");
        };
        assert_eq!(t0.verb, FillVerb::PartiallyFilled);
        assert!(t0.placed_here);
        assert_eq!(t0.fill_key, "k".repeat(64));
        let T1::Present(t1) = t1 else {
            panic!("amounts captured");
        };
        assert_eq!(t1.quantity, Some(0.25));
        assert_eq!(t1.average_price, Some(100.5));
    }
}

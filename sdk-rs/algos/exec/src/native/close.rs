//! `close`: sends each leg, then proves the full ones gone (TEAL-1180). Twin of cli-core's
//! `CloseCommand.ts` and `confirmClosed.ts`: same proof, same words.
use super::{Adapter, Host, nuke::FreshRead};
use crate::{call_outcome, message_of, placement::nearest, protection, rows};
use safe_cex_algos::executor::{Instant, sleep_ms};
use safe_cex_engine::model::PositionSide;
use serde_json::{Value, json};
use std::{future::Future, pin::pin, task::Poll};

const CONFIRM_MS: f64 = 5_000.;
const POLL_MS: u64 = 100;
const READ_AGAIN_MS: u64 = 500;
/// When a fresh read still out is given up: Bitget holds one for up to 5 s after a fill.
const READ_LIMIT_MS: f64 = 10_000.;

/// A full close the exchange accepted.
struct Sent {
    symbol: String,
    side: String,
    before: f64,
    /// What a current position list last showed; `None` when nothing proved it.
    proven: Option<f64>,
}
impl Sent {
    fn size_in<'a>(&self, rows: impl Iterator<Item = (&'a str, &'a str, f64)>) -> f64 {
        rows.filter(|(symbol, side, _)| *symbol == self.symbol && *side == self.side)
            .map(|(_, _, contracts)| contracts.abs())
            .sum()
    }
    fn still_open(&self, stored: f64, step: f64) -> String {
        let name = format!("{} {}", self.symbol, self.side);
        match self.proven {
            Some(size) if size < self.before => format!(
                "Your {name} is only partly closed: {} of {} is still open.",
                amount(size, step),
                amount(self.before, step)
            ),
            Some(size) if size > self.before => format!(
                "Your {name} is still open, and larger than before: {}, up from {}.",
                amount(size, step),
                amount(self.before, step)
            ),
            Some(size) => format!(
                "The close for {name} was accepted, but we haven’t seen it fill. {} may still be open.",
                amount(size, step)
            ),
            None => format!(
                "The close for {name} was placed, but isn’t confirmed yet. {} may still be open.",
                if stored > 0. {
                    amount(stored, step)
                } else {
                    "It".into()
                }
            ),
        }
    }
}
fn side_text(side: PositionSide) -> &'static str {
    match side {
        PositionSide::Long => "long",
        PositionSide::Short => "short",
    }
}
/// What is left can be smaller than one step: never call it 0.
fn amount(value: f64, step: f64) -> String {
    let rounded = if step > 0. {
        nearest(value, step)
    } else {
        value
    };
    (if rounded > 0. { rounded } else { value }).to_string()
}

impl Adapter {
    /// `args`: the positions, then the words to say and the `{symbols, side}` it covers, from `protection::close`.
    pub(super) async fn run_close(&self, args: &Value) -> Result<Value, Value> {
        let (positions, options) = (args[0].as_array().cloned().unwrap_or_default(), &args[1]);
        let size = options["size"].as_str();
        let (mut cuts, mut ids, mut failures) = (Vec::new(), Vec::new(), Vec::new());
        let (mut sent, mut placed) = (Vec::new(), 0usize);
        for position in &positions {
            let symbol = position["symbol"].as_str().unwrap_or_default();
            let leg = protection::prepare_close(position, size, &self.snapshot())
                .map_err(|message| json!({"message":message,"outcome":"notSent"}));
            let placement = match leg {
                Ok(leg) => {
                    cuts.extend(leg.cut);
                    self.place_close(leg.order).await.map(|ids| (ids, leg.full))
                }
                Err(error) => Err(error),
            };
            match placement {
                Ok((placed_ids, full)) => {
                    placed += 1;
                    ids.extend(placed_ids);
                    if full {
                        sent.push(Sent {
                            symbol: symbol.into(),
                            side: position["side"].as_str().unwrap_or_default().into(),
                            before: position["contracts"].as_f64().unwrap_or(0.).abs(),
                            proven: None,
                        });
                    }
                }
                Err(error) => {
                    failures.push((symbol, error));
                    if options["all"] != true {
                        break;
                    }
                }
            }
        }
        let whole = sent.len() == placed;
        self.confirm_closed(&mut sent).await;
        let mut said = cuts.join("\n");
        if !said.is_empty() {
            said.push('\n');
        }
        let may_be_open = options["mayBeOpen"].as_str().unwrap_or_default();
        // Nothing the close covers can be missing from the list it was read from.
        let settled =
            options["proven"] == true || options["symbols"].as_array().is_some_and(Vec::is_empty);
        if failures.is_empty() && sent.is_empty() {
            let success = &options[if whole { "closed" } else { "partial" }];
            let success = success.as_str().unwrap_or_default();
            said += &success.replace("{ok}", &placed.to_string());
            let none = options["none"].as_str();
            if !settled && !self.none_open(&positions, options).await {
                if placed == 0 {
                    return Err(json!({
                        "message":format!("{may_be_open} Nothing was closed. Check your positions."),
                        "outcome":"notSent"
                    }));
                }
                return Err(json!({
                    "message":format!("{said}. {may_be_open} Check your positions."),
                    "outcome":"unknown","partialOrderIds":ids,"partialOrderCount":placed
                }));
            }
            return Ok(json!({"summary":match none {
                Some(none) if placed == 0 => none.into(),
                Some(none) => format!("{said}\n{none}"),
                None => said,
            }}));
        }
        if placed == 0
            && let [(_, error)] = failures.as_mut_slice()
        {
            error["message"] = json!(format!("{said}{}", message_of(error)));
            return Err(error.take());
        }
        for (symbol, error) in &failures {
            said += &format!("{symbol}: {}\n", message_of(error));
            ids.extend(
                error["partialOrderIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
        let outcomes: Vec<_> = failures.iter().map(|(_, e)| call_outcome(e)).collect();
        let unknown = outcomes.iter().filter(|o| **o == "unknown").count();
        let mut parts = Vec::new();
        if outcomes.len() > unknown {
            parts.push(format!(
                "{} position(s) not closed.",
                outcomes.len() - unknown
            ));
        }
        if unknown > 0 {
            parts.push(format!(
                "{unknown} position(s) not confirmed and may still be open."
            ));
        }
        if !sent.is_empty() {
            let store = self.snapshot();
            parts.extend(sent.iter().map(|close| {
                let market = rows(&store, "markets")
                    .iter()
                    .find(|m| m["symbol"] == close.symbol.as_str());
                let step = market.map_or(0., |m| m["precision"]["amount"].as_f64().unwrap_or(0.));
                close.still_open(self.stored(close), step)
            }));
            parts.push("Check your positions before trying again.".into());
        }
        let others = !settled && placed > 0;
        if others {
            parts.push(may_be_open.into());
        }
        let outcome = if unknown > 0 || !sent.is_empty() || others {
            "unknown"
        } else if placed > 0 || outcomes.contains(&"rejected") {
            "rejected"
        } else {
            "notSent"
        };
        let mut error = json!({"message":said + &parts.join(" "),"outcome":outcome});
        if !ids.is_empty() {
            error["partialOrderIds"] = json!(ids);
        }
        if placed > 0 {
            error["partialOrderCount"] = json!(placed.max(ids.len()));
        }
        Err(error)
    }

    async fn place_close(&self, order: Value) -> Result<Vec<Value>, Value> {
        #[cfg(not(target_arch = "wasm32"))]
        self.check_action()?;
        if self.cx.scope.is_disposed() {
            return Err(json!({"message":"EXEC scope is disposed","outcome":"notSent"}));
        }
        match self.nuke_command("placeOrder", json!([order])).await? {
            Value::Array(ids) if ids.iter().all(Value::is_string) => Ok(ids),
            _ => Err(
                json!({"message":"The exchange reply didn’t confirm this order. Check your open orders before trying again.","outcome":"unknown"}),
            ),
        }
    }

    /// Acceptance is not a close: waits until one read shows every side flat, and leaves in `sent`
    /// what is not proven gone. A side seen flat before is asked again with the others.
    async fn confirm_closed(&self, sent: &mut Vec<Sent>) {
        let started = Instant::now();
        let elapsed = || started.elapsed().as_secs_f64() * 1000.;
        let gone = |close: &Sent| close.proven == Some(0.);
        while !sent.iter().all(gone) && !self.cx.scope.is_disposed() {
            let last = elapsed() >= CONFIRM_MS || self.past_deadline();
            // Until the store shows them gone, a read could only repeat that they are open.
            let looks_closed = sent
                .iter()
                .all(|close| gone(close) || self.stored(close) == 0.);
            if looks_closed || last {
                self.prove(sent, READ_LIMIT_MS - elapsed()).await;
            }
            if last {
                break;
            }
            if !sent.iter().all(gone) {
                sleep_ms(if looks_closed { READ_AGAIN_MS } else { POLL_MS }).await;
            }
        }
        sent.retain(|close| !gone(close));
    }

    /// Proof that nothing else the close covers is open: the engine's complete list, else a read
    /// issued now. A symbol the read skipped counts as open.
    async fn none_open(&self, closed: &[Value], options: &Value) -> bool {
        let covers = |symbol: &str, side: Option<&str>| {
            let symbols = options["symbols"].as_array();
            symbols.is_none_or(|symbols| symbols.iter().any(|s| s == symbol))
                && (options["side"] == "" || side.is_none_or(|side| options["side"] == side))
                && !closed
                    .iter()
                    .any(|p| p["symbol"] == symbol && side.is_some_and(|side| p["side"] == side))
        };
        {
            let store = self.cx.port.store();
            if store.loaded.is_some_and(|loaded| loaded.positions_complete) {
                return !store
                    .positions
                    .iter()
                    .any(|p| p.contracts != 0. && covers(&p.symbol, Some(side_text(p.side))));
            }
        }
        if !self.cx.port.capabilities().fresh_positions || self.past_deadline() {
            return false;
        }
        let read = within(self.read_fresh_positions(), READ_LIMIT_MS as u64).await;
        read.and_then(Result::ok).is_some_and(|read| {
            !read.skipped.iter().any(|symbol| covers(symbol, None))
                && !read
                    .open
                    .iter()
                    .any(|r| r.contracts != 0. && covers(&r.symbol, Some(r.side.as_str())))
        })
    }

    /// Reads a complete current list: one issued now, or the store with the engine's own proof
    /// where the venue has no such read. A resync empties the store without anything closing.
    async fn prove(&self, left: &mut [Sent], wait_ms: f64) {
        if self.cx.port.capabilities().fresh_positions {
            let read = within(self.read_fresh_positions(), wait_ms.max(0.) as u64).await;
            let read: Option<FreshRead> = read.and_then(Result::ok);
            for close in left {
                close.proven = read
                    .as_ref()
                    .filter(|read| !read.skipped.contains(&close.symbol))
                    .map(|read| {
                        close.size_in(
                            read.open
                                .iter()
                                .map(|r| (r.symbol.as_str(), r.side.as_str(), r.contracts)),
                        )
                    });
            }
            return;
        }
        let complete = {
            let store = self.cx.port.store();
            store.loaded.is_some_and(|loaded| loaded.positions_complete)
        };
        for close in left {
            close.proven = complete.then(|| self.stored(close));
        }
    }

    fn stored(&self, close: &Sent) -> f64 {
        let store = self.cx.port.store();
        close.size_in(
            store
                .positions
                .iter()
                .map(|p| (p.symbol.as_str(), side_text(p.side), p.contracts)),
        )
    }

    fn past_deadline(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.check_action().is_err();
        #[cfg(target_arch = "wasm32")]
        false
    }
}

/// `work`'s answer, or `None` once `ms` passed first.
async fn within<T>(work: impl Future<Output = T>, ms: u64) -> Option<T> {
    let (mut work, mut limit) = (pin!(work), pin!(sleep_ms(ms)));
    std::future::poll_fn(|cx| match work.as_mut().poll(cx) {
        Poll::Ready(value) => Poll::Ready(Some(value)),
        Poll::Pending => limit.as_mut().poll(cx).map(|()| None),
    })
    .await
}

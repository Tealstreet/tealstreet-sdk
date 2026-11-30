//! A plain limit amend's one `batchModify` row, read by what HL's answer proves.
//! HL cancels the original first, then places the new order under a new oid.
use super::custody::{MODIFY, table_message};
use super::*;
use safe_cex_engine::classify::{Native, NativeCode, WriteFact};
use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};

/// The new order failed after HL's cancel ran, so nothing rests (live 2026-12-01, TEAL-29).
const PLACEMENT_FAILED: &str = "Error placing new order during modify: ";

pub(super) fn unchanged(symbol: &str, detail: &str) -> String {
    safe_cex_engine::error::with_detail(&format!("Your {symbol} order was not changed"), detail)
}

impl Hyperliquid {
    pub(super) fn modify_reply(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        statuses: Vec<Status>,
    ) {
        match statuses.into_iter().next() {
            Some(Status::Resting { resting }) => {
                self.modify_applied(cx, &request, resting.oid, true)
            }
            Some(Status::Filled { filled }) => self.modify_applied(cx, &request, filled.oid, false),
            Some(Status::Error { error }) => match error.strip_prefix(PLACEMENT_FAILED) {
                Some(detail) => self.modify_lost(cx, &request, detail),
                None => self.modify_refused(cx, &request, &error),
            },
            _ => {
                let _ =
                    cx.http_write_unproven(&request.context, "Invalid Hyperliquid modify response");
                self.schedule_orders(cx);
                self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            }
        }
    }

    /// Accepted: the original is cancelled and the new oid rests (or filled) in its place.
    fn modify_applied(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        oid: u64,
        resting: bool,
    ) {
        let Effect::Modify { source, record } = &request.effect else {
            return;
        };
        let id = oid.to_string();
        let moved = id != source.id;
        let created = if moved { vec![id.clone()] } else { Vec::new() };
        if cx
            .http_write_fact(
                &request.context,
                WriteFact::Accepted { order_ids: created },
                None,
            )
            .is_err()
        {
            self.schedule_orders(cx);
            self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            return;
        }
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.settle(vec![ElementResult::Applied {
                effect: AppliedEffect::Amend,
                target_order_id: Some(source.id.clone()),
                position_key: None,
            }]);
        }
        self.acknowledge_order_write(cx, &source.symbol);
        if moved || !resting {
            self.account.suppressed.insert(source.id.clone(), cx.now);
            cx.store.remove_orders(&[&source.id]);
            self.account.pending.remove(&source.id);
        }
        let mut order = record.order.clone();
        order.id = id.clone();
        if let Some(cloid) = &order.client_order_id {
            self.account.records.insert(
                cloid.clone(),
                crate::account::Placement {
                    order: order.clone(),
                    at: cx.now,
                },
            );
        }
        if resting {
            order.status = OrderStatus::Open;
            // A stream row can precede the ACK; it keeps its own fills and status.
            if cx.store.order(&id).is_some() {
                cx.store.update_order(&id, |live| {
                    live.price = order.price;
                    live.client_order_id = order.client_order_id.clone();
                    live.time_in_force = order.time_in_force;
                });
            } else if !self.account.suppressed.contains_key(&id) {
                cx.store.upsert_order(order);
            }
        } else {
            if !self.spot_market(cx, &source.symbol) {
                self.schedule_position_refresh(cx, &source.symbol);
            }
            self.schedule_orders(cx);
        }
        if let Some(job) = self.trading.active.as_mut() {
            job.ids.push(id);
            job.effective = true;
        }
        if self.spot {
            self.refresh_account(cx);
        }
        self.pump_trades(cx);
    }

    /// HL's cancel ran and the new order was refused: the cancel-replace gone outcome.
    fn modify_lost(&mut self, cx: &mut Cx<'_, Pending>, request: &Request, detail: &str) {
        let Effect::Modify { source, .. } = &request.effect else {
            return;
        };
        let native = Native {
            code: NativeCode::None,
            message: table_message(detail),
        };
        let recorded = cx
            .classify_write(&request.context, &MODIFY, Some(&native), detail)
            .and_then(|fact| {
                cx.http_write_fact(
                    &request.context,
                    WriteFact::Failed {
                        fact,
                        known_effects: true,
                    },
                    None,
                )
            });
        self.schedule_orders(cx);
        if recorded.is_err() {
            self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            return;
        }
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.settle(vec![ElementResult::Applied {
                effect: AppliedEffect::Cancel,
                target_order_id: Some(source.id.clone()),
                position_key: None,
            }]);
            // `finish_trade` notes the lost order and keeps the outcome Unknown, as cancel-replace does.
            job.effective = true;
            job.replacing_order = Some(source.symbol.clone());
        }
        let error = VenueError::new(detail)
            .kind(ErrorKind::Rejected)
            .outcome(Outcome::Rejected)
            .venue_message(native.message);
        self.finish_trade(cx, Err(error));
    }

    /// Refused before the cancel, leaving the order as it was, or an unproven refusal.
    fn modify_refused(&mut self, cx: &mut Cx<'_, Pending>, request: &Request, text: &str) {
        let Effect::Modify { source, .. } = &request.effect else {
            return;
        };
        let native = Native {
            code: NativeCode::None,
            message: table_message(text),
        };
        let fact = match cx.classify_write(&request.context, &MODIFY, Some(&native), text) {
            Ok(fact) => fact,
            Err(_) => {
                self.schedule_orders(cx);
                self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
                return;
            }
        };
        let refused = matches!(
            fact.error().outcome,
            Some(Outcome::Rejected | Outcome::NotSent)
        );
        // The published refusal is the recorded fact's own text.
        let fact = match refused {
            true => cx.classify_write(
                &request.context,
                &MODIFY,
                Some(&native),
                unchanged(&source.symbol, text),
            ),
            false => Ok(fact),
        };
        let Ok(fact) = fact else {
            self.schedule_orders(cx);
            self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            return;
        };
        let error = fact.error().clone();
        let recorded = cx.http_write_fact(
            &request.context,
            WriteFact::Failed {
                fact,
                known_effects: false,
            },
            None,
        );
        if recorded.is_err() {
            self.schedule_orders(cx);
            self.finish_trade(cx, Err(unproven("Invalid Hyperliquid modify response")));
            return;
        }
        let row = if refused {
            ElementResult::NotSent {
                error: Some(Box::new(error.clone())),
            }
        } else {
            self.schedule_orders(cx);
            ElementResult::Unknown {
                error: Box::new(error.clone()),
            }
        };
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.settle(vec![row]);
        }
        self.finish_trade(cx, Err(error));
    }
}

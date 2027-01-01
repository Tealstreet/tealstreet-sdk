//! Which classic entries' attached stop loss and take profit are not known. Bitget's
//! open-orders list names the ones an entry has. A private message that does not name them says
//! nothing, and an edit that took it for "none" would leave them out.
use crate::account::{is_algo, is_preset_child};
use crate::trading::native_id;
use crate::wire::{Envelope, Identifier, OrderRow};
use crate::{BitgetFutures, Pending};
use safe_cex_engine::model::{Order, OrderStatus, OrderType};
use safe_cex_engine::{Command, Cx, Store};
use serde::Deserialize;
use serde_json::value::RawValue;

pub(crate) const UNREAD: &str = "Bitget hasn’t confirmed this order’s stop loss and take profit yet, so it wasn’t changed. Try again in a moment.";

/// What one row says of its entry's presets.
pub(crate) struct Named {
    id: String,
    told: bool,
    stop_loss: Option<f64>,
    take_profit: Option<f64>,
    price: f64,
    amount: f64,
    filled: f64,
}

impl BitgetFutures {
    /// `None` for a row that holds no classic entry still resting. `listed`: a row of the list.
    pub(crate) fn named_presets(
        &self,
        row: &OrderRow<'_>,
        orders: &[Order],
        listed: bool,
    ) -> Option<Named> {
        let entry = orders.iter().find(|order| order.parent_id.is_none())?;
        (!self.account.uta
            && row.plan_type.is_empty()
            && entry.kind == OrderType::Limit
            && entry.status == OrderStatus::Open)
            .then(|| Named {
                id: entry.id.clone(),
                told: listed || row.names_presets(),
                stop_loss: entry.stop_loss,
                take_profit: entry.take_profit,
                price: entry.price,
                amount: entry.amount,
                filled: entry.filled,
            })
    }

    /// Before the row goes in: it would take away what an earlier one told. Known to have none is
    /// no answer either, as the message may be about one just added elsewhere, unless it tells of a fill.
    pub(crate) fn presets_untold(&mut self, store: &Store, named: &Named) {
        let first_of_ours = self.account.plain_entries.remove(&named.id).is_some();
        // One that shows a stop loss or take profit tells of a change, whatever else it says.
        let shows_none = named.stop_loss.is_none() && named.take_profit.is_none();
        let only_filled = (store.order(&named.id)).is_some_and(|order| {
            order.stop_loss.is_none()
                && order.take_profit.is_none()
                && order.filled < named.filled
                && (order.price, order.amount) == (named.price, named.amount)
        });
        if !named.told && !(shows_none && (first_of_ours || only_filled)) {
            self.account.presets_unread.insert(named.id.clone());
        }
    }

    /// An entry of ours that carries neither, whichever of its answer and its first message comes
    /// first. A later message is about a change.
    pub(crate) fn presets_none(&mut self, store: &Store, now: f64, id: &str) {
        self.account.presets_unread.remove(id);
        if store.order(id).is_none() {
            self.account.plain_entries.insert(id.to_owned(), now);
        }
    }

    /// After it: only what the store now holds counts as known.
    pub(crate) fn presets_told(&mut self, store: &Store, named: &Named) {
        if self.trade_active() {
            (self.account).note_shown(&named.id, [named.stop_loss, named.take_profit]);
        }
        if named.told
            && (store.order(&named.id)).is_some_and(|order| {
                order.stop_loss == named.stop_loss && order.take_profit == named.take_profit
            })
        {
            self.account.presets_unread.remove(&named.id);
        }
    }

    pub(crate) fn presets_unread(&self, entry: &str) -> bool {
        !self.account.uta && self.account.presets_unread.contains(entry)
    }

    /// The entry a command would change without knowing its presets: an edit of it or of one of
    /// them, and a cancel of only one of them.
    pub(crate) fn untold_entry(
        &self,
        cx: &Cx<'_, Pending>,
        command: &Command,
        read: &[String],
    ) -> Option<Order> {
        let (ids, cancel): (Vec<&str>, bool) = match command {
            Command::AmendOrder { id, .. } => (vec![id], false),
            Command::CancelOrders { ids, .. } => (ids.iter().map(String::as_str).collect(), true),
            Command::CancelOrdersWithSymbols { orders, .. } => {
                (orders.iter().map(|order| order.id.as_str()).collect(), true)
            }
            _ => return None,
        };
        let ids: Vec<&str> = ids.iter().map(|id| self.row_now(cx.store, id)).collect();
        ids.iter().find_map(|id| {
            let order = cx.store.order(id)?;
            let entry = cx.store.order(&native_id(order))?;
            let asks = !cancel
                || is_algo(order.kind)
                    && is_preset_child(order)
                    && !ids.contains(&entry.id.as_str());
            (asks && self.presets_unread(&entry.id) && !read.contains(&entry.id))
                .then(|| entry.clone())
        })
    }

    /// The entry's own row of the open-orders list.
    pub(crate) fn take_presets(&mut self, cx: &mut Cx<'_, Pending>, entry: &Order, body: &str) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct List<'a> {
            #[serde(borrow)]
            entrusted_list: Vec<&'a RawValue>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Row<'a> {
            #[serde(borrow)]
            order_id: Identifier<'a>,
        }
        let Some(list) = serde_json::from_str::<Envelope<List<'_>>>(body)
            .ok()
            .and_then(|envelope| envelope.checked().ok())
        else {
            return;
        };
        let own = |raw: &&&RawValue| {
            serde_json::from_str::<Row<'_>>(raw.get())
                .is_ok_and(|row| row.order_id.text() == entry.id)
        };
        let Some(row) = (list.entrusted_list.iter().find(own))
            .and_then(|raw| serde_json::from_str::<OrderRow<'_>>(raw.get()).ok())
        else {
            return;
        };
        let Ok(orders) = self.map_order(cx, &row) else {
            return;
        };
        let Some(named) = self
            .named_presets(&row, &orders, true)
            .filter(|named| named.id == entry.id)
        else {
            return;
        };
        cx.store.update_order(&entry.id, |order| {
            order.stop_loss = named.stop_loss;
            order.take_profit = named.take_profit;
        });
        for leg in orders.into_iter().filter(is_preset_child) {
            cx.store.upsert_order(leg);
        }
        self.presets_told(cx.store, &named);
    }
}

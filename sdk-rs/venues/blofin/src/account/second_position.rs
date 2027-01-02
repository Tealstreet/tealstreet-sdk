//! BloFin holds a cross and an isolated position of one coin and side apart (TEAL-1603). They share
//! an ID, so the store lists one and names the other as its `SecondPosition`.
use super::*;

fn flat(position: &Position) -> bool {
    position.contracts == 0.0
}

impl Account {
    pub(super) fn second_rows(&self) -> Vec<SecondPosition> {
        let mut rows: Vec<_> = self
            .second
            .values()
            .map(|p| SecondPosition {
                id: p.id.clone(),
                symbol: p.symbol.clone(),
                side: p.side,
                margin_type: p.margin_type.unwrap_or(MarginType::Cross),
                contracts: p.contracts,
            })
            .collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        rows
    }

    /// The one a resting order closes, else cross. After a restart only such an order brings an isolated
    /// one opened first back to the top: BloFin's rows don't say which came first.
    fn mode_to_list(&self, store: &safe_cex_engine::Store, position: &Position) -> MarginType {
        let closes = match position.side {
            PositionSide::Long => OrderSide::Sell,
            PositionSide::Short => OrderSide::Buy,
        };
        let closed = |mode: &str| {
            store.orders().iter().any(|order| {
                order.symbol == position.symbol
                    && order.side == closes
                    && order.reduce_only
                    && order.status == OrderStatus::Open
                    && (self.sources.get(&order.id)).is_some_and(|s| s.margin_mode == mode)
            })
        };
        if closed("isolated") && !closed("cross") {
            MarginType::Isolated
        } else {
            MarginType::Cross
        }
    }
}

impl Blofin {
    /// Of a list's rows, keeps those to list and files each second position. While both are open the
    /// listed one stays. A `partial` list doesn't settle a second position it leaves out.
    pub(super) fn set_second_apart(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: Vec<Position>,
        partial: bool,
    ) -> Vec<Position> {
        let before = std::mem::take(&mut self.account.second);
        let mut listed: Vec<Position> = Vec::with_capacity(rows.len());
        for mut row in rows {
            let twin =
                (listed.iter_mut()).find(|p| p.id == row.id && p.margin_type != row.margin_type);
            let Some(twin) = twin else {
                listed.push(row);
                continue;
            };
            if flat(&row) {
                continue;
            }
            if flat(twin) {
                *twin = row;
                continue;
            }
            let held = (cx.store.position(&row.id))
                .filter(|held| !flat(held))
                .and_then(|held| held.margin_type);
            let mode = held.unwrap_or_else(|| self.account.mode_to_list(cx.store, &row));
            if row.margin_type == Some(mode) {
                std::mem::swap(twin, &mut row);
            }
            self.account.second.insert(row.id.clone(), row);
        }
        if partial {
            for (id, second) in before {
                let beside = |p: &Position| p.id == id && p.margin_type != second.margin_type;
                if listed.iter().any(beside) {
                    self.account.second.entry(id).or_insert(second);
                }
            }
        }
        self.publish_second(cx);
        listed
    }

    /// The first order list may show that the other position is the one to list.
    pub(super) fn relist_by_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        let ids: Vec<_> = self.account.second.keys().cloned().collect();
        for id in ids {
            let (Some(second), Some(listed)) = (
                self.account.second.get(&id),
                cx.store.position(&id).cloned(),
            ) else {
                continue;
            };
            if second.margin_type != Some(self.account.mode_to_list(cx.store, second)) {
                continue;
            }
            if let Some(second) = self.account.second.insert(id, listed) {
                self.position_settings(cx, std::slice::from_ref(&second));
                cx.store.upsert_position(second);
            }
        }
        self.publish_second(cx);
    }

    fn publish_second(&self, cx: &mut Cx<'_, Pending>) {
        let rows = self.account.second_rows();
        if rows != cx.store.second_positions() {
            cx.store.set_second_positions(rows);
        }
    }

    /// The position list is whole and current, so a second position missing from it is not open.
    pub(crate) fn lists_every_position(&self, store: &safe_cex_engine::Store) -> bool {
        store.positions_complete()
            && !store.loaded().positions_stale
            && !self.account.multi_position
    }
}

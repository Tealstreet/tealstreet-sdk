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

    /// Remembers when BloFin says a position was opened.
    pub(super) fn note_opened(&mut self, position: &Position, at: f64) {
        let opened = self.opened.entry(position.id.clone()).or_default();
        opened[usize::from(position.margin_type == Some(MarginType::Isolated))] = at;
    }

    /// The margin mode of the position opened first, so a restart lists the same one again.
    fn opened_first(&self, id: &str) -> Option<MarginType> {
        let [cross, isolated] = *self.opened.get(id)?;
        (cross > 0.0 && isolated > 0.0 && cross != isolated).then_some(if cross < isolated {
            MarginType::Cross
        } else {
            MarginType::Isolated
        })
    }
}

impl Blofin {
    /// Of a list's rows, keeps those to list and files each second position: the one opened later.
    /// So while both are open the listed one stays. A `partial` list doesn't settle a second position it leaves out.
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
            let held = (cx.store.position(&row.id)).filter(|held| !flat(held));
            let mode = (self.account.opened_first(&row.id))
                .or(held.and_then(|held| held.margin_type))
                .unwrap_or(MarginType::Cross);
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

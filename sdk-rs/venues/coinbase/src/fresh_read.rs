//! `readPositions` (TEAL-1180): answers from a list requested after the command. US futures read
//! `/cfm/positions`, perpetuals drb's `get_positions`; a portfolio uses one of them, so one count
//! numbers its reads.
use crate::{Coinbase, Pending, ProductKind};
use safe_cex_engine::fresh_positions::{self, FreshPositions};
use safe_cex_engine::{Cx, ErrorKind, VenueError};

#[derive(Default)]
pub(crate) struct Reads {
    waiting: FreshPositions,
    /// The last positions read issued; at most one is out.
    issued: u32,
}
impl Reads {
    pub(crate) fn issue(&mut self) {
        self.issued += 1;
    }
    pub(crate) fn retired(&mut self, owner: safe_cex_engine::request_context::Owner) {
        self.waiting.retired(owner);
    }
}

impl Coinbase {
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        let refused = if self.options.spot_only {
            Some("Coinbase Spot has no positions to read")
        } else if !cx.store.loaded().positions {
            Some("Coinbase positions are not loaded")
        } else {
            None
        };
        if let Some(message) = refused {
            let error = VenueError::new(message).kind(ErrorKind::InvalidInput);
            fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.reads.issued + 1;
        if self.reads.waiting.admit(cx, vec![(0, need)]) {
            self.issue_owed_positions(cx);
        }
    }

    /// Sends the read a waiter still needs. One already out may predate it, so that one ends first.
    fn issue_owed_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.reads.waiting.owed(0) {
            return;
        }
        if self.private_drb.enabled {
            self.drb_read_positions(cx);
        } else if self.account.kind == Some(ProductKind::Spot) {
            // A portfolio with no futures account holds no positions: there is nothing to ask.
            cx.store.set_no_positions();
            self.reads.issue();
            self.positions_landed(cx, Ok(Vec::new()));
        } else {
            self.advanced_read_positions(cx);
        }
    }

    /// The read that was out ended. `Ok` names the symbols on no listed market.
    pub(crate) fn positions_landed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Result<Vec<String>, VenueError>,
    ) {
        let issued = self.reads.issued;
        match read {
            Ok(skipped) => self.reads.waiting.committed(cx, 0, issued, &skipped),
            Err(error) => self.reads.waiting.failed(cx, 0, issued, &error),
        }
        self.issue_owed_positions(cx);
    }

    /// The account changed while the list was out, so it may be older than the change: ask again.
    /// With no list yet, nothing loads until one lands, so that asks at once too.
    pub(crate) fn positions_overtaken(&mut self, cx: &mut Cx<'_, Pending>) {
        self.issue_owed_positions(cx);
        if !self.private_drb.enabled && !cx.store.loaded().positions {
            self.advanced_read_positions(cx);
        }
    }

    /// No read can be sent now, so every waiter hears why.
    pub(crate) fn positions_unreadable(&mut self, cx: &mut Cx<'_, Pending>, error: &VenueError) {
        if self.reads.waiting.owed(0) {
            self.reads.waiting.failed(cx, 0, u32::MAX, error);
        }
    }
}

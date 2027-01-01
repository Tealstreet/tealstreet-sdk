//! BingX's VENUE_STATE section (`Venue::export_venue_state`): what a frame-fed
//! engine's writes read that the store frames do not carry. Places, leverage
//! and price moves read an unknown position mode first, and amends need each open order's native
//! observation (kind, position side, attached, native status).
//!
//! Version 6, little-endian: a version byte; a flags byte (mode known); the
//! observations sorted by order id, each as strings (a u32 length and UTF-8
//! bytes) plus an attached byte. The observed order itself is the store's: a
//! frame-fed engine's ingested ORDERS are its reconcile.
//! Attachment byte: 0 absent, 1 present, 2 unknown; native fences follow the rows.
//! A final JSON string carries native placement links and pending legs.
//! Versions 1 and 2 cannot prove absence; v1 also omits typed native originals.
use super::{LINKED_DURING, Observation, Trading, UNKNOWN_DURING, cascade, protection};
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::restart_state::Refusal;

const VERSION: u8 = 6;
const MODE_KNOWN: u8 = 1;
/// The restart record's own version, apart from the handoff section's.
const RESTART_VERSION: u8 = 2;
/// The record one tab kept for itself, taken in once.
const TAB_RESTART_VERSION: u8 = 1;

fn put_str(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let length = self.u32()? as usize;
        Some(std::str::from_utf8(self.take(length)?).ok()?.to_owned())
    }
}

/// One decoded observation: order id, native kind, position side, attached, native status.
type Row = (
    String,
    String,
    String,
    Option<bool>,
    String,
    Option<protection::Original>,
);

type Decoded = (bool, Vec<Row>, Vec<String>, Vec<String>, cascade::LinkState);

fn decode(bytes: &[u8]) -> Option<Decoded> {
    let mut reader = Reader(bytes);
    let version = reader.u8()?;
    if !matches!(version, 1..=VERSION) {
        return None;
    }
    let mode_known = reader.u8()? & MODE_KNOWN != 0;
    let mut rows = Vec::new();
    for _ in 0..reader.u32()? {
        let (id, kind, side) = (reader.string()?, reader.string()?, reader.string()?);
        let attached = match reader.u8()? {
            0 if version >= 3 => Some(false),
            0 => None,
            1 => Some(true),
            2 if version >= 3 => None,
            _ => return None,
        };
        let status = reader.string()?;
        let original = if version >= 2 {
            let original = reader.string()?;
            if original.is_empty() {
                None
            } else {
                Some(serde_json::from_str(&original).ok()?)
            }
        } else {
            None
        };
        rows.push((id, kind, side, attached, status, original));
    }
    let mut fences = Vec::new();
    if version >= 3 {
        for _ in 0..reader.u32()? {
            fences.push(reader.string()?);
        }
    }
    let mut unknown = Vec::new();
    if version >= 3 {
        for _ in 0..reader.u32()? {
            unknown.push(reader.string()?);
        }
    }
    let mut links = if version >= 4 {
        let links: cascade::LinkState = serde_json::from_str(&reader.string()?).ok()?;
        links.valid().then_some(links)?
    } else {
        cascade::LinkState::default()
    };
    if version < 6 {
        links.legacy();
    }
    if version < 5 {
        links.pending_incomplete = true;
    }
    reader
        .0
        .is_empty()
        .then_some((mode_known, rows, fences, unknown, links))
}

impl Trading {
    pub(crate) fn export_venue_state(&self, mode_known: bool) -> Vec<u8> {
        let mut out = vec![VERSION, if mode_known { MODE_KNOWN } else { 0 }];
        // Sorted, so unchanged state encodes to unchanged bytes and is not resent.
        let mut ids: Vec<&String> = self.observed.keys().collect();
        ids.sort();
        out.extend_from_slice(&(ids.len() as u32).to_le_bytes());
        for id in ids {
            let seen = &self.observed[id];
            put_str(&mut out, id);
            put_str(&mut out, &seen.native_kind);
            put_str(&mut out, &seen.position_side);
            out.push(match seen.attached {
                Some(false) => 0,
                Some(true) => 1,
                None => 2,
            });
            put_str(&mut out, &seen.native_status);
            put_str(
                &mut out,
                &seen
                    .original
                    .as_ref()
                    .map(|v| serde_json::to_string(v).expect("native scalar provenance"))
                    .unwrap_or_default(),
            );
        }
        let mut fences: Vec<_> = self.native_protection.iter().collect();
        fences.sort();
        out.extend_from_slice(&(fences.len() as u32).to_le_bytes());
        for id in fences {
            put_str(&mut out, id);
        }
        let mut unknown: Vec<_> = self.unconfirmed_protection.iter().collect();
        unknown.sort();
        out.extend_from_slice(&(unknown.len() as u32).to_le_bytes());
        for id in unknown {
            put_str(&mut out, id);
        }
        put_str(
            &mut out,
            &serde_json::to_string(&self.links.snapshot(&self.jobs)).expect("bracket links"),
        );
        out
    }

    /// The bracket links this account's engines share, across restarts and tabs
    /// (TEAL-501): a version byte and their JSON. Only the links travel;
    /// observations and fences are re-read by each engine. `None` writes nothing.
    pub(crate) fn export_restart_links(
        &mut self,
        store: &safe_cex_engine::Store,
    ) -> Option<Vec<u8>> {
        let mut out = vec![RESTART_VERSION];
        serde_json::to_writer(&mut out, &self.links.export_shared(&self.jobs, store)?)
            .expect("bracket links");
        Some(out)
    }

    /// Merge [`Trading::export_restart_links`] in; refused, applying nothing,
    /// for another version, malformed JSON, links outside their bounds or a
    /// record claiming lost pending evidence.
    pub(crate) fn restore_restart_links(&mut self, bytes: &[u8]) -> Result<(), Refusal> {
        let (&version, json) = bytes.split_first().ok_or(Refusal::Malformed)?;
        let record = match version {
            RESTART_VERSION => serde_json::from_slice(json),
            TAB_RESTART_VERSION => serde_json::from_slice(json).map(cascade::Record::from_links),
            _ => return Err(Refusal::Version),
        }
        .map_err(|_| Refusal::Malformed)?;
        if !record.bounded() {
            return Err(Refusal::TooLarge);
        }
        if !record.valid() {
            return Err(Refusal::Malformed);
        }
        self.links.merge_shared(record)
    }

    /// Note what a complete account order read sent at `listed` proves closed.
    pub(crate) fn observe_restart_links(
        &mut self,
        store: &safe_cex_engine::Store,
        listed: Option<f64>,
    ) {
        self.links.observe(store, listed);
    }

    /// Brackets dropped for room that were not known closed.
    pub(crate) fn restart_links_dropped(&self) -> u32 {
        self.links.dropped_open()
    }

    /// Bracket legs whose exact order ID this engine holds.
    pub(crate) fn restart_link_count(&self) -> u32 {
        self.links.leg_count()
    }

    /// Replace the observations with a data source's; `false` leaves them as
    /// they were when the bytes are not a version this build reads.
    pub(crate) fn apply_venue_state(
        &mut self,
        bytes: &[u8],
        store: &safe_cex_engine::Store,
    ) -> bool {
        let Some((mode_known, rows, fences, unknown, links)) = decode(bytes) else {
            return false;
        };
        self.mode_known = mode_known;
        self.links.import(links);
        self.native_protection.extend(fences);
        self.native_protection.extend(
            rows.iter()
                .filter(|row| row.3 == Some(true))
                .map(|row| row.0.clone()),
        );
        for run in self.jobs.values_mut() {
            if let Some(source) = run.job.amend_source.as_ref() {
                run.job.attachment_unconfirmed |= self.unconfirmed_protection.contains(source)
                    || self.native_protection.contains(source);
                // The data source's own doubt or proof, not a row that merely left.
                run.job.attachment_seen |=
                    unknown.contains(source) || self.native_protection.contains(source);
            }
        }
        if bytes[0] >= 3 {
            self.unconfirmed_protection.clear();
        }
        self.unconfirmed_protection.extend(unknown);
        self.unconfirmed_protection.extend(
            rows.iter()
                .filter(|row| row.3.is_none())
                .map(|row| row.0.clone()),
        );
        for run in self.jobs.values_mut() {
            if let Some(source) = run.job.amend_source.as_ref() {
                let unknown = self.unconfirmed_protection.contains(source);
                // Omission after source retirement is not REST proof of absent protection.
                if unknown
                    || !rows
                        .iter()
                        .any(|row| row.0 == *source && row.3 == Some(false))
                {
                    // Only a bare omission may be settled by re-reading the source.
                    let cause = if self.native_protection.contains(source) {
                        Some(LINKED_DURING)
                    } else if unknown {
                        Some(UNKNOWN_DURING)
                    } else {
                        None
                    };
                    if let Some(cause) = cause {
                        run.job.attachment_evidence = true;
                        run.job.attachment_cause.get_or_insert_with(|| cause.into());
                    }
                    self.unconfirmed_protection.insert(source.clone());
                    run.job.attachment_unconfirmed = true;
                }
                run.job.amend_source_terminal |= store
                    .order(source)
                    .is_none_or(|order| order.status != OrderStatus::Open);
            }
        }
        // A frame arrival cannot translate the source's local receipt clock.
        // Drop proof, retaining the monotonic clocks that fence older in-flight rows.
        self.references
            .values_mut()
            .for_each(protection::References::invalidate);
        self.observed.clear();
        // Held until their order is ingested: unchanged state is never resent.
        self.pending_observed = rows
            .into_iter()
            .map(|(id, kind, side, attached, status, original)| {
                (id, (kind, side, attached, status, original))
            })
            .collect();
        self.refresh_observed(store);
        true
    }

    /// Frame-fed: the ingested orders are the reconcile, so observations follow
    /// them and close with them.
    pub(crate) fn refresh_observed(&mut self, store: &safe_cex_engine::Store) {
        let ready: Vec<String> = self
            .pending_observed
            .keys()
            .filter(|id| store.order(id).is_some())
            .cloned()
            .collect();
        for id in ready {
            if let (
                Some((native_kind, position_side, attached, native_status, original)),
                Some(order),
            ) = (self.pending_observed.remove(&id), store.order(&id))
            {
                if let Some(parent) = order.parent_id.as_ref() {
                    self.native_protection.insert(parent.clone());
                    self.native_protection.insert(id.clone());
                }
                self.observed.insert(
                    id,
                    Observation {
                        order: order.clone(),
                        native_kind,
                        position_side,
                        attached,
                        native_status,
                        original,
                    },
                );
            }
        }
        self.observed.retain(|id, seen| match store.order(id) {
            Some(order) if order.status == OrderStatus::Open => {
                seen.order = order.clone();
                true
            }
            _ => false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_versions_without_pending_overflow_evidence_import_as_pending_unknown() {
        for version in 1..=4 {
            let mut legacy = vec![version, MODE_KNOWN];
            legacy.extend_from_slice(&0u32.to_le_bytes());
            if version >= 3 {
                legacy.extend_from_slice(&[0; 8]);
            }
            if version == 4 {
                put_str(
                    &mut legacy,
                    r#"{"placed":[],"pending":[],"incomplete":false}"#,
                );
            }
            let mut trading = Trading::default();
            assert!(trading.apply_venue_state(&legacy, &safe_cex_engine::Store::default()));
            let state = trading.export_venue_state(true);
            let links = serde_json::to_value(decode(&state).unwrap().4).unwrap();
            assert_eq!(links["pending_incomplete"], true, "version={version}");
        }
    }

    #[test]
    fn version_five_imports_links_and_pending_without_new_authority() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let payload = serde_json::json!({
            "placed": [["701", client]], "pending": [client], "pending_incomplete": false,
            "scopes": [[client, "ETHUSDT"]], "superseded": [["701", "702", client]]
        })
        .to_string();
        let mut legacy = vec![5, MODE_KNOWN];
        legacy.extend_from_slice(&[0; 12]);
        put_str(&mut legacy, &payload);
        let links = serde_json::to_value(decode(&legacy).unwrap().4).unwrap();
        assert_eq!(links["placed"][0][0], "701");
        assert_eq!(links["pending"][0], client);
        assert_eq!(links["pending_incomplete"], false);
        assert_eq!(links["scopes"], serde_json::json!([]));
        assert_eq!(links["superseded"], serde_json::json!([]));
    }

    #[test]
    fn legacy_frames_cannot_clear_unknown_protection_by_omitting_its_row() {
        for version in [1, 2] {
            for include_other in [false, true] {
                let mut copy = Trading::default();
                copy.observe_protection_evidence("pending-source".into(), false);
                let mut legacy = vec![version, MODE_KNOWN];
                legacy.extend_from_slice(&u32::from(include_other).to_le_bytes());
                if include_other {
                    for field in ["other-order", "LIMIT", "BOTH"] {
                        put_str(&mut legacy, field);
                    }
                    legacy.push(0);
                    put_str(&mut legacy, "NEW");
                    if version == 2 {
                        put_str(&mut legacy, "");
                    }
                }
                assert!(copy.apply_venue_state(&legacy, &safe_cex_engine::Store::default()));
                assert!(
                    copy.unconfirmed_protection.contains("pending-source"),
                    "version={version} include_other={include_other}: legacy omission cannot reconcile protection"
                );
                if include_other {
                    assert!(copy.unconfirmed_protection.contains("other-order"));
                }
            }
        }
    }

    #[test]
    fn venue_state_round_trips_against_the_store_and_refuses_other_versions() {
        let mut store = safe_cex_engine::Store::default();
        use safe_cex_engine::model::{Order, OrderSide, OrderType};
        let order = Order {
            id: "1".into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            price: 100.,
            amount: 1.,
            filled: 0.,
            remaining: 1.,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        };
        store.set_orders(vec![order.clone()]);
        let mut market = order.clone();
        market.kind = OrderType::Market;
        market.price = 0.0;
        let mut control = Trading::default();
        control.observe_order(&market, "MARKET", "LONG", Some(false), "NEW");
        control.observe_order(&market, "MARKET", "LONG", None, "NEW");
        assert_eq!(control.observed[&market.id].attached, Some(false));
        assert!(!control.unconfirmed_protection.contains(&market.id));
        let mut source = Trading::default();
        source.observe_order(&order, "LIMIT", "LONG", Some(false), "NEW");
        source.observe_original("1", Some(serde_json::from_str(r#"{"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","positionSide":"LONG","quantity":1,"price":100}"#).unwrap()));
        let closed = Order {
            id: "2".into(),
            ..order.clone()
        };
        source.observe_order(&closed, "STOP_MARKET", "BOTH", Some(true), "NEW");
        source.observe_protection_evidence("retired-parent".into(), true);
        source
            .unconfirmed_protection
            .insert("pending-source".into());
        let bytes = source.export_venue_state(true);

        let mut copy = Trading::default();
        assert!(copy.apply_venue_state(&bytes, &store));
        assert!(copy.mode_known);
        assert!(copy.native_protection.contains("retired-parent"));
        assert!(copy.unconfirmed_protection.contains("pending-source"));
        // Only orders the store holds open are observed; the other waits.
        assert_eq!(copy.observed.len(), 1);
        assert_eq!(copy.pending_observed.len(), 1);
        let seen = &copy.observed["1"];
        assert_eq!(
            (
                seen.native_kind.as_str(),
                seen.position_side.as_str(),
                seen.attached,
                seen.native_status.as_str()
            ),
            ("LIMIT", "LONG", Some(false), "NEW")
        );
        assert!(seen.order == order);
        assert!(seen.original.is_some());

        let mut other = bytes.clone();
        other[0] = VERSION + 1;
        assert!(!copy.apply_venue_state(&other, &store));
        assert!(!copy.apply_venue_state(&bytes[..bytes.len() - 1], &store));
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(!copy.apply_venue_state(&trailing, &store));
        assert_eq!(
            copy.observed.len(),
            1,
            "a refused state leaves the applied one"
        );

        let mut legacy = vec![1, MODE_KNOWN];
        legacy.extend_from_slice(&2u32.to_le_bytes());
        for (id, kind, side, attached) in [
            ("1", "LIMIT", "LONG", false),
            ("2", "STOP_MARKET", "BOTH", true),
        ] {
            for text in [id, kind, side] {
                put_str(&mut legacy, text);
            }
            legacy.push(u8::from(attached));
            put_str(&mut legacy, "NEW");
        }
        assert!(copy.apply_venue_state(&legacy, &store));
        assert!(copy.mode_known);
        assert!(
            copy.observed["1"].original.is_none(),
            "v1 must remove old v2 restoration authority"
        );
        assert!(copy.pending_observed["2"].4.is_none());
        assert_eq!(copy.observed["1"].native_kind, "LIMIT");
        assert!(copy.unconfirmed_protection.contains("1"));
        assert!(copy.native_protection.contains("2"));
        assert_eq!(copy.pending_observed["2"].0, "STOP_MARKET");
        assert!(!copy.apply_venue_state(&legacy[..legacy.len() - 1], &store));
        legacy.push(0);
        assert!(!copy.apply_venue_state(&legacy, &store));

        // A later frame carrying the order completes its waiting observation.
        store.set_orders(vec![order.clone(), closed.clone()]);
        copy.refresh_observed(&store);
        assert_eq!(copy.observed.len(), 2);
        assert!(copy.pending_observed.is_empty());
        assert_eq!(copy.observed["2"].native_kind, "STOP_MARKET");

        // A frame that closes the orders drops their observations.
        store.set_orders(vec![]);
        copy.refresh_observed(&store);
        assert!(copy.observed.is_empty());
    }
}

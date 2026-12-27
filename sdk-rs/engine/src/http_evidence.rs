//! One retained-evidence budget, independent of native execution classification.
use super::{Error, WriteResult};
use crate::{ErrorCause, ErrorKind, Outcome, Partial, VenueError};
use std::collections::HashSet;

pub(super) const MAX_ATTEMPTS: usize = 256;
pub(super) const ID_COUNT: usize = 4_096;
const ID_BYTES: usize = 256 * 1024;
const ID_FIELD: usize = 1_024;
const TEXT_BYTES: usize = 64 * 1024;
#[cfg(feature = "serial-plans")]
pub(super) const RETAINED_TEXT_BYTES: usize = TEXT_BYTES;
const TEXT_FIELD: usize = 4_096;
const TRUNCATED: &str = "[truncated]";
const ID_OVERFLOW: &str = " [truncated IDs: reconcile remaining identities through reads]";

/// Envelope eligibility for a native codec, never proof of native acceptance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResponseProof {
    NativeCodec,
    Unproven(ErrorKind, Option<ErrorCause>),
}

impl ResponseProof {
    pub(crate) fn from_status(status: u16) -> Self {
        match status {
            408 => Self::Unproven(ErrorKind::Timeout, Some(ErrorCause::WriteHttp4xx)),
            429 => Self::Unproven(ErrorKind::RateLimited, Some(ErrorCause::WriteHttp4xx)),
            500.. => Self::Unproven(
                ErrorKind::VenueUnavailable,
                ErrorCause::unproven_write_http(status),
            ),
            _ => Self::NativeCodec,
        }
    }

    pub(crate) fn error(self) -> Option<VenueError> {
        match self {
            Self::NativeCodec => None,
            Self::Unproven(kind, cause) => {
                let mut error = VenueError::new(crate::UNKNOWN_HTTP_OUTCOME_TEXT)
                    .kind(kind)
                    .outcome(Outcome::Unknown);
                error.cause_code = cause;
                Some(error)
            }
        }
    }
}

/// Native diagnostics and exact identities only. This grants no execution,
/// classification, caller-leg attribution, authentication or retry authority.
pub struct UnprovenEvidence {
    budget: EvidenceBudget,
    error: VenueError,
    id_overflow: bool,
    /// The rows this reply answers, by position. Empty while another request is still out:
    /// a waiting row may then be that request's, so none takes this reply's words.
    answered: Vec<usize>,
    others_out: bool,
}

impl UnprovenEvidence {
    pub(super) fn new(mut budget: EvidenceBudget, status: u16) -> Result<Self, Error> {
        let mut error = ResponseProof::from_status(status)
            .error()
            .ok_or(Error::Invalid)?;
        error.message = budget.text(&error.message);
        Ok(Self {
            budget,
            error,
            id_overflow: false,
            answered: Vec::new(),
            others_out: false,
        })
    }

    pub(super) fn native(mut budget: EvidenceBudget) -> Self {
        let mut error = VenueError::new("Native response does not prove the write outcome")
            .kind(ErrorKind::Internal)
            .outcome(Outcome::Unknown);
        error.message = budget.text(&error.message);
        Self {
            budget,
            error,
            id_overflow: false,
            answered: Vec::new(),
            others_out: false,
        }
    }

    /// Stop retaining identities after any invalid/over-budget identity. Never
    /// truncate an ID or substitute a planned caller identity for native proof.
    pub fn order_id(&mut self, id: &str) -> bool {
        if self.id_overflow {
            return false;
        }
        if id.is_empty() || !self.budget.admit_identity(id) {
            self.id_overflow = true;
            return false;
        }
        self.error
            .partial
            .get_or_insert_with(|| {
                Box::new(Partial {
                    order_ids: Vec::new(),
                    total: None,
                    failed_index: None,
                })
            })
            .order_ids
            .push(id.to_owned().into_boxed_str().into_string());
        true
    }

    pub fn venue_code(&mut self, code: &str) {
        if self.error.venue_code.is_none() {
            self.error.venue_code = Some(self.budget.text(code));
        }
    }

    pub fn venue_message(&mut self, message: &str) {
        if self.error.venue_message.is_none() {
            self.error.venue_message = Some(self.budget.text(message).into());
        }
    }

    /// Another request of this command was sent and has no answer yet.
    pub(super) fn others_out(&mut self, out: bool) {
        self.others_out = out;
    }

    /// The common error body's code and text, when the venue's hook kept neither, also on
    /// the unknown rows its write plan already copied (TEAL-1221).
    pub(crate) fn common_body(&mut self, body: &str) {
        if self.error.venue_code.is_some() || self.error.venue_message.is_some() {
            return;
        }
        let (code, message) = crate::unknown_cause::envelope(body);
        if let Some(code) = &code {
            self.venue_code(code);
        }
        if let Some(message) = &message {
            self.venue_message(&crate::diagnostic::scrub_text(message));
        }
        let Some(rows) = self.error.elements.as_mut() else {
            return;
        };
        for index in &self.answered {
            if let crate::write_plan::ElementResult::Unknown { error } = &mut rows.0[*index].result
            {
                error.venue_code.clone_from(&self.error.venue_code);
                error.venue_message.clone_from(&self.error.venue_message);
            }
        }
    }

    /// Venue context the sealed terminal must still carry, such as protective
    /// orders a multi-step command leaves unresolved. Budgeted like other text.
    pub fn note(&mut self, text: &str) {
        let text = self.budget.text(text);
        self.error.message = format!("{}. {text}", self.error.message);
        self.error.presents = true;
    }

    /// Preserve the venue's recorded logical facts when the engine seals an
    /// unproven response before the venue decoder runs. Pending rows stay Unknown.
    pub fn write_plan(&mut self, plan: &crate::write_plan::WritePlan) {
        let mut elements = plan.outcomes();
        let mut failure = self.error.clone();
        failure.elements = None;
        failure.partial = None;
        if self.others_out {
            failure.venue_code = None;
            failure.venue_message = None;
        }
        self.answered.clear();
        for (index, element) in elements.iter_mut().enumerate() {
            // A row another request already answered keeps that request's own reason (TEAL-1221).
            if let crate::write_plan::ElementResult::Unknown { error } = &mut element.result
                && error.kind.is_none()
                && error.venue_code.is_none()
                && error.venue_message.is_none()
            {
                **error = failure.clone();
                if !self.others_out {
                    self.answered.push(index);
                }
            }
        }
        self.error.elements = Some(Box::new(crate::write_plan::ElementOutcomes(elements)));
    }

    pub(crate) fn retry_after_ms(&mut self, delay: Option<f64>) {
        self.error.retry_after_ms = delay;
    }

    pub(super) fn finish(mut self) -> (EvidenceBudget, VenueError, bool) {
        if let Some(partial) = self.error.partial.as_mut() {
            partial.order_ids = std::mem::take(&mut partial.order_ids)
                .into_boxed_slice()
                .into_vec();
        }
        (self.budget, self.error, self.id_overflow)
    }
}

/// Entry budgets include duplicates and historical attempts. At overload,
/// retained prefixes follow admission order, not logical error selection order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct EvidenceBudget {
    ids: usize,
    id_bytes: usize,
    text_bytes: usize,
}

impl EvidenceBudget {
    pub(super) fn result(mut self, result: WriteResult) -> (Self, WriteResult, bool) {
        let (result, overflow) = match result {
            WriteResult::Accepted { order_ids } => {
                let (order_ids, overflow) = self.identities(order_ids);
                (WriteResult::Accepted { order_ids }, overflow)
            }
            WriteResult::Rejected(error) => {
                let (error, overflow) = self.normalize_error(error);
                (WriteResult::Rejected(error), overflow)
            }
            WriteResult::KnownPartial(error) => {
                let (error, overflow) = self.normalize_error(error);
                (WriteResult::KnownPartial(error), overflow)
            }
            WriteResult::PartialUnknown(error) => {
                let (error, overflow) = self.normalize_error(error);
                (WriteResult::PartialUnknown(error), overflow)
            }
            WriteResult::Failed(error) => {
                let (error, overflow) = self.normalize_error(error);
                (WriteResult::Failed(error), overflow)
            }
        };
        (self, result, overflow)
    }

    pub(super) fn error(
        mut self,
        mut error: VenueError,
        known: &HashSet<&str>,
    ) -> (Self, VenueError, bool) {
        let mut overflow = false;
        if let Some(partial) = error.partial.as_mut() {
            let mut retained = Vec::new();
            let mut copied = HashSet::new();
            for id in std::mem::take(&mut partial.order_ids) {
                // Borrow only canonical native identities. Neither this index
                // nor the terminal projection retains an unbounded fallback.
                if let Some(&native) = known.get(id.as_str()) {
                    if copied.insert(native) {
                        retained.push(native.to_owned());
                    }
                } else if self.admit_identity(&id) {
                    retained.push(id.into_boxed_str().into_string());
                } else {
                    overflow = true;
                    break;
                }
            }
            partial.order_ids = retained.into_boxed_slice().into_vec();
        }
        self.error_text(&mut error);
        (self, error, overflow)
    }

    /// A settled serial attempt's identities move to the command's streamed
    /// list, so they stop counting against the per-attempt identity budget.
    #[cfg(feature = "serial-plans")]
    pub(super) fn release_identities(&mut self, ids: &[String]) {
        for id in ids {
            self.ids = self
                .ids
                .checked_sub(1)
                .expect("released identities were admitted");
            self.id_bytes = (self.id_bytes)
                .checked_sub(std::mem::size_of::<String>() + id.len())
                .expect("released identity bytes were admitted");
        }
    }

    /// Append a venue's terminal note within the same text budget.
    #[cfg(feature = "http-plans")]
    pub(super) fn note(&mut self, message: &mut String, note: &str) {
        if note.is_empty() {
            return;
        }
        let note = self.text(note);
        // Display only: one action, last, and no part the message already carries.
        *message = crate::error::join_note(message, &note)
            .into_boxed_str()
            .into_string();
    }

    fn admit_identity(&mut self, id: &str) -> bool {
        let bytes = std::mem::size_of::<String>() + id.len();
        if self.ids == ID_COUNT || id.len() > ID_FIELD || bytes > ID_BYTES - self.id_bytes {
            return false;
        }
        self.ids += 1;
        self.id_bytes += bytes;
        true
    }

    fn identities(&mut self, ids: Vec<String>) -> (Vec<String>, bool) {
        let mut retained = Vec::new();
        let mut overflow = false;
        for id in ids {
            if !self.admit_identity(&id) {
                overflow = true;
                break;
            }
            // Box round-trip discards spare capacity instead of retaining an
            // arbitrarily large allocation for a small native identifier.
            retained.push(id.into_boxed_str().into_string());
        }
        (retained.into_boxed_slice().into_vec(), overflow)
    }

    fn normalize_error(&mut self, mut error: VenueError) -> (VenueError, bool) {
        self.error_text(&mut error);
        let mut overflow = false;
        if let Some(partial) = error.partial.as_mut() {
            (partial.order_ids, overflow) = self.identities(std::mem::take(&mut partial.order_ids));
        }
        (error, overflow)
    }

    fn error_text(&mut self, error: &mut VenueError) {
        error.message = self.text(&error.message);
        error.venue_code = error.venue_code.as_ref().map(|value| self.text(value));
        error.venue_message = error
            .venue_message
            .as_ref()
            .map(|value| self.text(value).into());
    }

    fn text(&mut self, source: &str) -> String {
        let remaining = TEXT_BYTES - self.text_bytes;
        if source.len() <= TEXT_FIELD && source.len() <= remaining {
            self.text_bytes += source.len();
            return source.to_owned().into_boxed_str().into_string();
        }
        let prefix = utf8_prefix(source, remaining.min(TEXT_FIELD - TRUNCATED.len()));
        self.text_bytes += prefix.len();
        // Marker bytes have a separate fixed ceiling: three fields per bounded
        // attempt, one terminal fallback and one terminal note. No text is
        // charged twice at seal.
        format!("{prefix}{TRUNCATED}")
            .into_boxed_str()
            .into_string()
    }
}

fn utf8_prefix(source: &str, limit: usize) -> &str {
    let mut end = source.len().min(limit);
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    &source[..end]
}

/// A note on an error that no journal projects, under a fresh text budget.
#[cfg(feature = "http-plans")]
pub(super) fn note_unprojected(error: &mut VenueError, note: &str) {
    EvidenceBudget::default().note(&mut error.message, note);
}

pub(super) fn default_report(message: &str) -> String {
    EvidenceBudget::default().text(message)
}

/// Retain the representative native message and add the explicit reason that a
/// sent command cannot seal success. This is final presentation, not new facts.
pub(super) fn mark_id_overflow(error: &mut VenueError) {
    let prefix = utf8_prefix(&error.message, TEXT_FIELD - ID_OVERFLOW.len());
    error.message = format!("{prefix}{ID_OVERFLOW}")
        .into_boxed_str()
        .into_string();
}

#[cfg(test)]
mod write_plan_tests {
    use super::*;
    use crate::write_plan::{Element, ElementResult, WritePlan};

    #[test]
    fn unproven_http_status_has_a_closed_serialized_cause() {
        for (status, cause) in [
            (408, "WRITE_HTTP_4XX"),
            (429, "WRITE_HTTP_4XX"),
            (503, "WRITE_HTTP_5XX"),
        ] {
            let error = ResponseProof::from_status(status).error().unwrap();
            let wire = serde_json::to_value(error).unwrap();
            assert_eq!(wire["outcome"], "unknown");
            assert_eq!(wire["causeCode"], cause);
        }
        let outside_http_range = ResponseProof::from_status(600).error().unwrap();
        assert_eq!(outside_http_range.outcome, Some(Outcome::Unknown));
        assert_eq!(outside_http_range.cause_code, None);
        assert!(ResponseProof::from_status(400).error().is_none());
    }

    #[cfg(feature = "http-plans")]
    #[test]
    fn a_terminal_note_adds_only_parts_the_presented_message_lacks() {
        const GUIDANCE: &str =
            "We couldn’t confirm this change. Check your open orders before trying again.";
        let note = |message: &str, note: &str| {
            let mut error = VenueError::new(message);
            note_unprojected(&mut error, note);
            error.message
        };
        let cancel = format!("Cancel not acknowledged. {GUIDANCE}");
        assert_eq!(note(&cancel, GUIDANCE), cancel);
        assert_eq!(
            note(&cancel, &format!("lost read; {GUIDANCE}")),
            "Cancel not acknowledged. We couldn’t confirm this change; lost read. Check your open orders before trying again."
        );
        assert_eq!(
            note("Refused by the venue", "lost read"),
            "Refused by the venue; lost read"
        );
        assert_eq!(
            note("Refused by the venue", &format!("lost read; {GUIDANCE}")),
            "Refused by the venue; lost read; We couldn’t confirm this change. Check your open orders before trying again."
        );
        // A whole matching part is dropped; a substring of an unrelated part is not.
        assert_eq!(
            note("Refused order 123", "order 12"),
            "Refused order 123; order 12"
        );
    }

    #[test]
    fn unproven_http_seal_preserves_prefix_pending_and_unissued_rows() {
        let mut plan = WritePlan::new(
            (0..3)
                .map(|index| Element {
                    index,
                    client_order_id: None,
                    role: None,
                })
                .collect(),
        );
        plan.record(
            0,
            ElementResult::Placed {
                order_ids: vec!["native-0".into()],
            },
        )
        .unwrap();
        plan.record(
            1,
            ElementResult::Unknown {
                error: Box::new(
                    VenueError::new("awaiting native response").outcome(Outcome::Unknown),
                ),
            },
        )
        .unwrap();
        let mut evidence = UnprovenEvidence::new(EvidenceBudget::default(), 503).unwrap();
        evidence.write_plan(&plan);
        evidence.write_plan(&plan);
        let (_, error, _) = evidence.finish();
        let elements = error.elements.unwrap();
        assert!(
            matches!(&elements[0].result, ElementResult::Placed { order_ids } if order_ids == &["native-0"])
        );
        assert!(
            matches!(&elements[1].result, ElementResult::Unknown { error }
            if error.kind == Some(ErrorKind::VenueUnavailable)
                && error.outcome == Some(Outcome::Unknown) && error.elements.is_none())
        );
        assert_eq!(elements[2].result, ElementResult::NotSent { error: None });
        assert!(matches!(
            plan.outcomes()[1].result,
            ElementResult::Unknown { .. }
        ));
    }
}

//! Telemetry-only projection after engine-owned mutation uncertainty sealing.
//! Venues opt in through `Venue::unknown_outcome_telemetry`; the default is inert.
//! The callback sees no request body, credentials or engine capabilities.
use super::{CommandId, Level, LogEvent, RequestId, VenueError};
use crate::log::Value;

/// The one event code for an Unknown write, whether engine or venue authored.
pub(crate) const OUTCOME_UNKNOWN: &str = "order.outcome_unknown";

/// Canonical venue-authored Unknown guidance; presentation only.
pub const UNKNOWN_OUTCOME_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";
/// Shared unproven-envelope guidance for HTTP and WebSocket mutations.
pub const UNKNOWN_HTTP_OUTCOME_TEXT: &str =
    "The exchange reply didn’t confirm this change. Check your open orders before trying again.";

/// The order-specific action that Unknown guidance ends with.
const ORDER_GUIDANCE: &str = "Check your open orders before trying again.";
/// The same action for a setting (leverage, margin type, position or STP mode), which is no order.
pub const SETTING_GUIDANCE: &str = "Check the setting before trying again.";

/// A setting command's terminal text, with the order action named as the setting.
pub(super) fn setting_guidance(message: &str) -> String {
    message.replace(ORDER_GUIDANCE, SETTING_GUIDANCE)
}

/// The same rewrite for a setting command's error and every write-plan element error inside it.
pub(super) fn apply_setting_guidance(error: &mut crate::error::VenueError) {
    error.message = setting_guidance(&error.message);
    if let Some(elements) = error.elements.as_deref_mut() {
        for element in &mut elements.0 {
            match &mut element.result {
                crate::write_plan::ElementResult::Unknown { error } => {
                    apply_setting_guidance(error)
                }
                crate::write_plan::ElementResult::NotSent { error: Some(error) } => {
                    apply_setting_guidance(error)
                }
                _ => {}
            }
        }
    }
}

/// Immutable facts after the engine sealed a released mutation Unknown.
/// No request, completion, classification, Store or retry authority is provided.
#[derive(Debug)]
pub struct EngineUnknownOutcome<'a> {
    pub now: f64,
    pub command: CommandId,
    pub request: RequestId,
    /// None for a transport failure without a complete HTTP response.
    pub status: Option<u16>,
    pub error: &'a VenueError,
}

/// Static telemetry projection: no mutable venue receiver or engine capability.
pub type UnknownOutcomeTelemetry = fn(&EngineUnknownOutcome<'_>) -> LogEvent;

/// Closed fields for a venue without its own projection: no venue text or URL. The message
/// is ours too, until the engine adds the exchange's cleaned reason to it (TEAL-1221).
pub(super) fn closed_event(facts: &EngineUnknownOutcome<'_>) -> LogEvent {
    let mut fields = vec![
        ("command", facts.command.into()),
        ("outcome", Value::StaticStr("unknown")),
        ("request", facts.request.0.to_string().into()),
    ];
    if let Some(status) = facts.status.filter(|status| (100..=599).contains(status)) {
        fields.push(("status", status.into()));
    }
    LogEvent {
        level: Level::Warn,
        code: OUTCOME_UNKNOWN,
        message: UNKNOWN_OUTCOME_TEXT.into(),
        fields,
    }
}

/// The command a venue's own Unknown event names: its numeric `command`
/// field, or the decimal suffix of a prefixed one such as `asterdex.7`.
pub(crate) fn reported_command(fields: &[(&'static str, Value)]) -> Option<CommandId> {
    let (_, value) = fields.iter().find(|(name, _)| *name == "command")?;
    if let Value::Num(number) = value {
        return (number.fract() == 0. && (0.0..=f64::from(CommandId::MAX)).contains(number))
            .then_some(*number as CommandId);
    }
    let text = value.as_str()?;
    let digits = text.bytes().rev().take_while(u8::is_ascii_digit).count();
    text[text.len() - digits..].parse().ok()
}

/// First engine-owned uncertainty for one bounded owner generation.
#[derive(Clone, Copy)]
pub(super) struct UnknownOutcomeSource {
    pub request: RequestId,
    pub status: Option<u16>,
    /// Only the sealed write journal made this Unknown: the venue saw a
    /// definite terminal, so the engine reports it unless the venue did.
    pub journal: bool,
    pub cause: Option<crate::ErrorCause>,
    /// A journal projection with no unreleased resend behind it (ID budget,
    /// unproven rows): reported only for a venue with its own projection.
    pub projected: bool,
}

impl UnknownOutcomeSource {
    /// The journal's own source, kept only when no engine source exists.
    /// `venue_unknown`: the venue failed the seal Unknown and owns its report.
    pub(super) fn retain_journal(
        slot: &mut Option<Self>,
        writes: &crate::request_context::CommandWrites,
        error: &VenueError,
        venue_unknown: bool,
    ) {
        if slot.is_some() || error.outcome != Some(crate::Outcome::Unknown) {
            return;
        }
        *slot = match writes.unreleased_resend_source() {
            Some((request, status)) => Some(Self {
                request,
                status: Some(status),
                journal: true,
                cause: None,
                projected: false,
            }),
            None if !venue_unknown => {
                writes
                    .latest_released_source()
                    .map(|(request, status)| Self {
                        request,
                        status,
                        journal: true,
                        cause: None,
                        projected: true,
                    })
            }
            None => None,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reported_command_is_its_number_or_decimal_suffix() {
        for (value, expected) in [
            (Value::Num(7.), Some(7)),
            (Value::Num(f64::from(CommandId::MAX)), Some(CommandId::MAX)),
            (Value::Num(7.5), None),
            (Value::Num(-1.), None),
            (Value::Num(f64::from(CommandId::MAX) + 1.), None),
            ("asterdex.12".into(), Some(12)),
            ("command-9".into(), Some(9)),
            (Value::StaticStr("3"), Some(3)),
            ("demo".into(), None),
            ("12.demo".into(), None),
            ("99999999999".into(), None),
            (Value::Bool(true), None),
        ] {
            let fields = [("outcome", Value::Num(1.)), ("command", value.clone())];
            assert_eq!(reported_command(&fields), expected, "{value:?}");
        }
        assert_eq!(reported_command(&[("request", Value::Num(7.))]), None);
    }

    #[test]
    fn the_closed_event_admits_only_a_real_http_status() {
        let error = VenueError::new("https://venue.test/order?signature=secret");
        for (status, kept) in [
            (Some(99), false),
            (Some(100), true),
            (Some(599), true),
            (Some(600), false),
            (None, false),
        ] {
            let event = closed_event(&EngineUnknownOutcome {
                now: 1.,
                command: 7,
                request: RequestId(11),
                status,
                error: &error,
            });
            assert_eq!(event.code, OUTCOME_UNKNOWN);
            assert_eq!(event.level, Level::Warn);
            assert_eq!(event.message, UNKNOWN_OUTCOME_TEXT);
            let mut fields = vec![
                ("command", Value::Num(7.)),
                ("outcome", Value::StaticStr("unknown")),
                ("request", "11".into()),
            ];
            if kept {
                fields.push(("status", status.unwrap().into()));
            }
            assert_eq!(event.fields, fields, "{status:?}");
        }
    }
}

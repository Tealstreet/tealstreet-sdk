//! An Unknown only the write journal makes: a released write is refused with a
//! granted resend that is never released. The engine reports it exactly once.
#![cfg(feature = "test-support")]
mod support;
use safe_cex_engine::book::Book;
use safe_cex_engine::classify::{CodeTable, Key, Native, NativeCode, Row, Verdict};
use safe_cex_engine::request_context::{
    Context, Operation, Policy, ReconciliationData, RetryPolicy,
};
use safe_cex_engine::signing::{
    self, Algorithm, Capability, Identities, Identity, KeyRef, PayloadPart, SignError, SignFuture,
    SignRequest, SignResult, Signer,
};
use safe_cex_engine::test_support::{outcome_unknown_events, prepared_actions};
use safe_cex_engine::{
    Action, Command, Cx, Engine, EngineUnknownOutcome, ErrorKind, Event, Level, LogEvent, Method,
    Notice, Outcome, RequestId, Response, SocketId, TimerId, UNKNOWN_OUTCOME_TEXT,
    UnknownOutcomeTelemetry, Value, Venue, VenueError,
};
use safe_cex_engine::{DispatchContext, SignStep};

const SIGNATURE: CodeTable = CodeTable {
    rows: &[Row {
        key: Key::Int(1022),
        verdict: Verdict::RefusedResend(ErrorKind::AuthInvalid),
        only: None,
    }],
    success: &[],
    unlisted: Verdict::Unknown(None),
    status: &[],
};

/// What the venue does once its first released write is refused with a grant.
#[derive(Clone, Copy, PartialEq)]
enum After {
    /// The resend is never released; the venue ends it NotSent.
    Unsent,
    /// As `Unsent`, and the venue reports its own Unknown before the terminal.
    ReportEarly,
    /// As `Unsent`, and the venue reports its own Unknown after the terminal.
    ReportLate,
    /// As `Unsent`, after a venue Unknown report naming another command.
    ReportOther,
    /// As `Unsent`, after a venue Unknown report naming no command, emitted
    /// while the refused write's reply is delivered.
    ReportUnnamed,
    /// `ReportEarly` for the first command only, then `Unsent`.
    ReportFirst,
    /// As `Unsent`; the venue's own report comes from a signing refusal
    /// during the next drain's dispatch, after the journal Unknown is pending.
    ReportInDrain,
    /// The resend is released.
    Released,
    /// No resend: the refusal itself is the NotSent terminal.
    Abandon,
}

struct Demo<const HOOK: bool> {
    after: After,
    /// Reconciliation captures so far; the resend's refuses before release.
    captures: std::cell::Cell<u32>,
}

fn hook(facts: &EngineUnknownOutcome<'_>) -> LogEvent {
    LogEvent {
        level: Level::Warn,
        code: "order.outcome_unknown",
        message: UNKNOWN_OUTCOME_TEXT.into(),
        fields: vec![
            ("command", format!("demo.{}", facts.command).into()),
            ("request", facts.request.0.to_string().into()),
            ("hook", true.into()),
        ],
    }
}

/// Refuses every signature, inside the drain that dispatches it.
struct Refusing;
impl Signer for Refusing {
    fn immediate(&self) -> bool {
        true
    }
    fn can_sign(&self, _: &KeyRef, _: Algorithm) -> Capability {
        Capability::Supported
    }
    fn sign(&self, _: SignRequest) -> SignFuture {
        Box::pin(std::future::ready(Err(SignError::Refused)))
    }
    fn sign_ready(&self, _: &SignRequest) -> Option<Result<SignResult, SignError>> {
        Some(Err(SignError::Refused))
    }
}

struct Recipe;
impl SignStep for Recipe {
    fn freshness_ms(&self) -> f64 {
        5_000.
    }
    fn prepare(
        &mut self,
        _: &mut Action,
        _: &DispatchContext<'_>,
    ) -> Result<SignRequest, SignError> {
        Ok(SignRequest {
            receipt: Default::default(),
            context: Default::default(),
            operations: vec![signing::Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: KeyRef("account/primary".into()),
                payload: vec![PayloadPart::Bytes {
                    bytes: b"{}".to_vec(),
                }],
            }],
        })
    }
    fn apply(&mut self, _: &mut Action, _: &SignResult) -> Result<(), SignError> {
        panic!("every signature is refused")
    }
}

fn post(cx: &mut Cx<'_, Context>, context: Context) {
    cx.request_managed(
        context.clone(),
        None,
        Method::Post,
        "https://venue.test/order".into(),
        Some("{}".into()),
        context,
    )
    .unwrap();
}

fn not_sent() -> VenueError {
    VenueError::new("refused before resending").outcome(Outcome::NotSent)
}

impl<const HOOK: bool> Venue for Demo<HOOK> {
    type Pending = Context;
    fn unknown_outcome_telemetry() -> Option<UnknownOutcomeTelemetry> {
        HOOK.then_some(hook)
    }
    fn start(&mut self, _: &mut Cx<'_, Context>) {}
    fn on_open(&mut self, _: &mut Cx<'_, Context>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, Context>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, Context>, _: SocketId, _: u16) {}
    fn on_timer(&mut self, _: &mut Cx<'_, Context>, _: TimerId) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, Context>, _: Context, _: &str) {
        panic!("managed failure uses its typed callback")
    }
    fn on_sign_error(&mut self, cx: &mut Cx<'_, Context>, _: Context, _: VenueError) {
        assert!(
            self.after == After::ReportInDrain,
            "only the report request signs"
        );
        let fields = vec![("command", "venue.7".into()), ("venue", true.into())];
        cx.event(Level::Warn, "order.outcome_unknown", "venue", fields);
    }
    fn on_http_failed(&mut self, cx: &mut Cx<'_, Context>, context: Context, error: VenueError) {
        cx.fail_context(&context, error).unwrap();
    }
    fn capture_http_reconciliation(
        &self,
        _: &Context,
    ) -> Result<ReconciliationData, safe_cex_engine::request_context::Error> {
        self.captures.set(self.captures.get() + 1);
        // Each command's second capture is its resend's.
        if self.captures.get().is_multiple_of(2) && self.after != After::Released {
            return Err(safe_cex_engine::request_context::Error::Revoked);
        }
        ReconciliationData::new("journal-demo".into())
    }
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Context>,
        resend: Context,
        _: safe_cex_engine::request_context::Error,
        error: VenueError,
    ) {
        let report = |command: Value| -> Vec<(&'static str, Value)> {
            vec![("command", command), ("venue", true.into())]
        };
        let error = error.outcome(Outcome::NotSent);
        let after = match self.after {
            After::ReportFirst if self.captures.get() == 2 => After::ReportEarly,
            After::ReportFirst => After::Unsent,
            after => after,
        };
        match after {
            After::ReportEarly => {
                let fields = report("venue.7".into());
                cx.event(Level::Warn, "order.outcome_unknown", "venue", fields);
                cx.fail_context(&resend, error).unwrap();
            }
            After::ReportLate => {
                cx.fail_context(&resend, error).unwrap();
                let fields = report("venue.7".into());
                cx.event(Level::Warn, "order.outcome_unknown", "venue", fields);
            }
            After::ReportOther => {
                let fields = report(Value::Num(8.));
                cx.event(Level::Warn, "order.outcome_unknown", "venue", fields);
                cx.fail_context(&resend, error).unwrap();
            }
            After::ReportInDrain => {
                cx.fail_context(&resend, error).unwrap();
                let request = cx.request(
                    Method::Post,
                    "https://venue.test/report".into(),
                    vec![],
                    Some("{}".into()),
                    resend,
                );
                cx.sign_http(request, Box::new(Recipe));
            }
            After::Unsent | After::ReportUnnamed => cx.fail_context(&resend, error).unwrap(),
            After::ReportFirst | After::Released | After::Abandon => panic!("no refused resend"),
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Context>, context: Context, response: Response<'_>) {
        if response.body != "signature" {
            cx.done_context(&context, "[]".into()).unwrap();
            return;
        }
        let native = Native {
            code: NativeCode::Int(1022),
            message: "signature refused",
        };
        let (_, grant) = cx
            .http_write_failure(&context, &SIGNATURE, Some(&native), "signature", None)
            .unwrap();
        if self.after == After::Abandon {
            cx.fail_context(&context, not_sent()).unwrap();
            return;
        }
        let resend = cx
            .http_resend_context(&context, grant.expect("resend grant"))
            .unwrap();
        if self.after == After::ReportUnnamed {
            let fields = vec![("venue", true.into())];
            cx.event(Level::Warn, "order.outcome_unknown", "venue", fields);
        }
        post(cx, resend);
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Context>, _: Command) {
        let context = cx
            .admit_http_command(Policy {
                operation: Operation::Mutation,
                credential: None,
                timeout_ms: 1000,
                pacing: None,
                retry: RetryPolicy::DefinitiveRefusal,
            })
            .unwrap();
        post(cx, context);
    }
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

fn requests(actions: &[Action]) -> Vec<RequestId> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Http(request) => Some(request.id),
            _ => None,
        })
        .collect()
}

fn market() -> safe_cex_engine::model::Market {
    use safe_cex_engine::model::{Limits, Market, MinMax, Precision};
    Market {
        id: "BTCUSD".into(),
        symbol: "BTCUSD".into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USD".into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.001,
                max: 100.,
            },
            leverage: MinMax { min: 1., max: 100. },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: None,
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}

fn released<const HOOK: bool>(after: After) -> (Engine<Demo<HOOK>>, RequestId) {
    let mut engine = support::seeded_engine(Demo::<HOOK> {
        after,
        captures: Default::default(),
    });
    engine.store_mut().set_markets(vec![market()]);
    if after == After::ReportInDrain {
        engine
            .set_identities(Identities {
                primary: Some(Identity::new(
                    KeyRef("account/primary".into()),
                    Some(KeyRef("account/primary".into())),
                )),
                ..Default::default()
            })
            .unwrap();
        engine
            .set_signer(Some(std::sync::Arc::new(Refusing)))
            .unwrap();
    }
    engine.start(0.);
    engine.drain_actions().for_each(drop);
    engine.handle(
        1.,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![],
        }),
    );
    let sent = requests(&prepared_actions(&mut engine, 2.));
    assert_eq!(sent.len(), 1);
    (engine, sent[0])
}

fn place(engine: &mut Engine<impl Venue>, now: f64) -> RequestId {
    engine.handle(
        now,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![],
        }),
    );
    let sent = requests(&prepared_actions(engine, now));
    assert_eq!(sent.len(), 1);
    sent[0]
}

fn reply(
    engine: &mut Engine<impl Venue>,
    request: RequestId,
    status: u16,
    body: &str,
) -> Vec<Action> {
    engine.handle(
        3.,
        Event::HttpResponse {
            request,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    prepared_actions(engine, 3.)
}

fn terminal(actions: &[Action]) -> &VenueError {
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "{actions:?}");
    failures[0]
}

fn later(engine: &mut Engine<impl Venue>) -> Vec<Action> {
    engine.handle(
        4.,
        Event::TimerFired {
            timer: TimerId(u64::MAX),
        },
    );
    prepared_actions(engine, 4.)
}

#[test]
fn an_unreleased_resend_reports_the_released_write_once() {
    for status in [200, 400] {
        let (mut engine, first) = released::<false>(After::Unsent);
        let actions = reply(&mut engine, first, status, "signature");
        assert!(
            requests(&actions).is_empty(),
            "the resend is never released"
        );
        assert_eq!(terminal(&actions).outcome, Some(Outcome::Unknown));
        let events = outcome_unknown_events(&actions);
        assert_eq!(events.len(), 1, "{status}: {events:?}");
        assert_eq!(events[0].level, Level::Warn);
        assert_eq!(events[0].message, UNKNOWN_OUTCOME_TEXT);
        assert_eq!(
            events[0].fields,
            vec![
                ("command", Value::Num(7.)),
                ("outcome", "unknown".into()),
                ("request", first.0.to_string().into()),
                ("status", Value::Num(status.into())),
            ]
        );
        assert!(outcome_unknown_events(&later(&mut engine)).is_empty());
    }
}

#[test]
fn a_venue_hook_projects_the_journal_unknown() {
    let (mut engine, first) = released::<true>(After::Unsent);
    let actions = reply(&mut engine, first, 400, "signature");
    assert_eq!(terminal(&actions).outcome, Some(Outcome::Unknown));
    let events = outcome_unknown_events(&actions);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].fields.contains(&("hook", true.into())));
    assert!(events[0].fields.contains(&("command", "demo.7".into())));
    assert!(
        events[0]
            .fields
            .contains(&("request", first.0.to_string().into()))
    );
}

#[test]
fn a_venue_report_before_or_after_the_terminal_is_the_only_report() {
    for after in [After::ReportEarly, After::ReportLate, After::ReportUnnamed] {
        let (mut engine, first) = released::<true>(after);
        let actions = reply(&mut engine, first, 400, "signature");
        assert_eq!(terminal(&actions).outcome, Some(Outcome::Unknown));
        let events = outcome_unknown_events(&actions);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(events[0].fields.contains(&("venue", true.into())));
        assert!(outcome_unknown_events(&later(&mut engine)).is_empty());
    }
}

#[test]
fn a_venue_report_for_another_command_does_not_suppress_this_one() {
    let (mut engine, first) = released::<false>(After::ReportOther);
    let actions = reply(&mut engine, first, 400, "signature");
    assert_eq!(terminal(&actions).outcome, Some(Outcome::Unknown));
    let events = outcome_unknown_events(&actions);
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events[1].fields.contains(&("command", Value::Num(7.))));
}

#[test]
fn a_definite_terminal_reports_nothing() {
    for hook in [false, true] {
        let actions = if hook {
            let (mut engine, first) = released::<true>(After::Abandon);
            reply(&mut engine, first, 400, "signature")
        } else {
            let (mut engine, first) = released::<false>(After::Abandon);
            reply(&mut engine, first, 400, "signature")
        };
        assert_ne!(terminal(&actions).outcome, Some(Outcome::Unknown));
        assert!(outcome_unknown_events(&actions).is_empty(), "{actions:?}");
    }
    let (mut engine, first) = released::<false>(After::Released);
    let resend = requests(&reply(&mut engine, first, 400, "signature"));
    assert_eq!(resend.len(), 1);
    let done = reply(&mut engine, resend[0], 200, "placed");
    assert!(outcome_unknown_events(&done).is_empty());
}

/// N3 twin: once the resend is released, its own engine-owned loss is the one
/// report. A journal report widened past an unreleased resend would add a second.
#[test]
fn a_released_resend_lost_in_transport_reports_once_naming_the_resend() {
    let (mut engine, first) = released::<true>(After::Released);
    let refused = reply(&mut engine, first, 400, "signature");
    assert!(outcome_unknown_events(&refused).is_empty());
    let resend = requests(&refused);
    assert_eq!(resend.len(), 1);
    engine.handle(
        4.,
        Event::HttpFailed {
            request: resend[0],
            error: "connection reset",
        },
    );
    let lost = prepared_actions(&mut engine, 4.);
    assert_eq!(terminal(&lost).outcome, Some(Outcome::Unknown));
    let events = outcome_unknown_events(&lost);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0]
            .fields
            .contains(&("request", resend[0].0.to_string().into()))
    );
    // Without a venue hook the engine-owned loss stays unpublished, as before.
    let (mut plain, first) = released::<false>(After::Released);
    let resend = requests(&reply(&mut plain, first, 400, "signature"));
    plain.handle(
        4.,
        Event::HttpFailed {
            request: resend[0],
            error: "connection reset",
        },
    );
    let lost = prepared_actions(&mut plain, 4.);
    assert_eq!(terminal(&lost).outcome, Some(Outcome::Unknown));
    assert!(outcome_unknown_events(&lost).is_empty());
}

/// A finished command's venue report does not suppress a later command that
/// reuses its ID.
#[test]
fn a_reused_command_id_is_reported_again() {
    let (mut engine, first) = released::<false>(After::ReportFirst);
    let reported = reply(&mut engine, first, 400, "signature");
    let events = outcome_unknown_events(&reported);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].fields.contains(&("venue", true.into())));
    let again = place(&mut engine, 5.);
    let actions = reply(&mut engine, again, 400, "signature");
    assert_eq!(terminal(&actions).outcome, Some(Outcome::Unknown));
    let events = outcome_unknown_events(&actions);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0]
            .fields
            .contains(&("request", again.0.to_string().into()))
    );
}

/// The flush runs at the end of the drain, after its internal dispatch: a venue
/// report produced by that dispatch still suppresses the pending journal event.
#[test]
fn the_flush_follows_the_drains_own_dispatch() {
    let (mut engine, first) = released::<false>(After::ReportInDrain);
    let actions = reply(&mut engine, first, 400, "signature");
    assert_eq!(terminal(&actions).outcome, Some(Outcome::Unknown));
    let events = outcome_unknown_events(&actions);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].fields.contains(&("venue", true.into())));
    assert!(outcome_unknown_events(&later(&mut engine)).is_empty());
}

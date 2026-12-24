//! Two write legs on one command. The root leg's resend is never released;
//! the sibling leg is accepted, or lost in transport as the engine-owned source.
#![cfg(feature = "test-support")]
mod support;
use safe_cex_engine::book::Book;
use safe_cex_engine::classify::{CodeTable, Key, Native, NativeCode, Row, Verdict, WriteFact};
use safe_cex_engine::request_context::{
    Context, Operation, Policy, ReconciliationData, RetryPolicy,
};
use safe_cex_engine::test_support::{outcome_unknown_events, prepared_actions};
use safe_cex_engine::{
    Action, Command, Cx, Engine, EngineUnknownOutcome, ErrorKind, Event, Level, LogEvent, Method,
    Notice, Outcome, RequestId, Response, SocketId, TimerId, UNKNOWN_OUTCOME_TEXT,
    UnknownOutcomeTelemetry, Value, Venue, VenueError,
};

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

struct Demo<const HOOK: bool> {
    captures: std::cell::Cell<u32>,
}

fn hook(facts: &EngineUnknownOutcome<'_>) -> LogEvent {
    LogEvent {
        level: Level::Warn,
        code: "order.outcome_unknown",
        message: UNKNOWN_OUTCOME_TEXT.into(),
        fields: vec![
            ("command", facts.command.into()),
            ("request", facts.request.0.to_string().into()),
            ("hook", true.into()),
        ],
    }
}

fn policy() -> Policy {
    Policy {
        operation: Operation::Mutation,
        credential: None,
        timeout_ms: 1000,
        pacing: None,
        retry: RetryPolicy::DefinitiveRefusal,
    }
}

fn post(cx: &mut Cx<'_, (Context, bool)>, context: Context, sibling: bool) {
    let url = if sibling { "sibling" } else { "root" };
    cx.request_managed(
        context.clone(),
        None,
        Method::Post,
        format!("https://venue.test/{url}"),
        Some("{}".into()),
        (context, sibling),
    )
    .unwrap();
}

impl<const HOOK: bool> Venue for Demo<HOOK> {
    type Pending = (Context, bool);
    fn unknown_outcome_telemetry() -> Option<UnknownOutcomeTelemetry> {
        HOOK.then_some(hook)
    }
    fn start(&mut self, _: &mut Cx<'_, Self::Pending>) {}
    fn on_open(&mut self, _: &mut Cx<'_, Self::Pending>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, Self::Pending>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, Self::Pending>, _: SocketId, _: u16) {}
    fn on_timer(&mut self, _: &mut Cx<'_, Self::Pending>, _: TimerId) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, Self::Pending>, _: Self::Pending, _: &str) {
        panic!("managed failure uses its typed callback")
    }
    // The sibling's transport loss is engine-recorded; the root seals later.
    fn on_http_failed(&mut self, _: &mut Cx<'_, Self::Pending>, _: Self::Pending, _: VenueError) {}
    fn capture_http_reconciliation(
        &self,
        _: &Self::Pending,
    ) -> Result<ReconciliationData, safe_cex_engine::request_context::Error> {
        self.captures.set(self.captures.get() + 1);
        // Sibling, root, then the root's resend, which is refused before release.
        if self.captures.get() == 3 {
            return Err(safe_cex_engine::request_context::Error::Revoked);
        }
        ReconciliationData::new("journal-demo".into())
    }
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        (resend, _): Self::Pending,
        _: safe_cex_engine::request_context::Error,
        error: VenueError,
    ) {
        cx.fail_context(&resend, error.outcome(Outcome::NotSent))
            .unwrap();
    }
    fn on_response(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        (context, sibling): Self::Pending,
        _: Response<'_>,
    ) {
        if sibling {
            cx.http_write_fact(
                &context,
                WriteFact::Accepted {
                    order_ids: vec!["sibling".into()],
                },
                None,
            )
            .unwrap();
            return;
        }
        let native = Native {
            code: NativeCode::Int(1022),
            message: "signature refused",
        };
        let (_, grant) = cx
            .http_write_failure(&context, &SIGNATURE, Some(&native), "signature", None)
            .unwrap();
        let resend = cx
            .http_resend_context(&context, grant.expect("resend grant"))
            .unwrap();
        post(cx, resend, false);
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Self::Pending>, _: Command) {
        let root = cx.admit_http_command(policy()).unwrap();
        let sibling = cx.http_leg_context(&root, policy()).unwrap();
        post(cx, sibling, true);
        post(cx, root, false);
    }
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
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

/// (engine, sibling request, root request)
fn sent<const HOOK: bool>() -> (Engine<Demo<HOOK>>, RequestId, RequestId) {
    let mut engine = support::seeded_engine(Demo::<HOOK> {
        captures: Default::default(),
    });
    engine.store_mut().set_markets(vec![market()]);
    engine.start(0.);
    engine.drain_actions().for_each(drop);
    engine.handle(
        1.,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![],
        }),
    );
    let requests: Vec<_> = prepared_actions(&mut engine, 2.)
        .into_iter()
        .filter_map(|action| match action {
            Action::Http(request) => Some((request.id, request.url)),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 2, "{requests:?}");
    let find = |url: &str| {
        requests
            .iter()
            .find(|(_, u)| u.ends_with(url))
            .expect("leg request")
            .0
    };
    (engine, find("sibling"), find("root"))
}

fn reply(
    engine: &mut Engine<impl Venue>,
    request: RequestId,
    status: u16,
    now: f64,
) -> Vec<Action> {
    engine.handle(
        now,
        Event::HttpResponse {
            request,
            response: Response {
                status,
                headers: "",
                body: "{}",
            },
        },
    );
    prepared_actions(engine, now)
}

fn terminal(actions: &[Action]) -> Option<Outcome> {
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error.outcome),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "{actions:?}");
    failures[0]
}

/// M13: the accepted sibling is not the released write the journal names.
#[test]
fn an_accepted_sibling_is_not_named_for_the_roots_unreleased_resend() {
    let (mut engine, sibling, root) = sent::<false>();
    let accepted = reply(&mut engine, sibling, 201, 3.);
    assert!(outcome_unknown_events(&accepted).is_empty());
    let actions = reply(&mut engine, root, 400, 4.);
    assert_eq!(terminal(&actions), Some(Outcome::Unknown));
    let events = outcome_unknown_events(&actions);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0].fields,
        vec![
            ("command", Value::Num(7.)),
            ("outcome", "unknown".into()),
            ("request", root.0.to_string().into()),
            ("status", Value::Num(400.)),
        ]
    );
}

/// M2: an engine-owned loss on the sibling stays the one source.
#[test]
fn a_sibling_lost_in_transport_stays_the_source() {
    let (mut engine, sibling, root) = sent::<true>();
    engine.handle(
        3.,
        Event::HttpFailed {
            request: sibling,
            error: "connection reset",
        },
    );
    assert!(outcome_unknown_events(&prepared_actions(&mut engine, 3.)).is_empty());
    let actions = reply(&mut engine, root, 400, 4.);
    assert_eq!(terminal(&actions), Some(Outcome::Unknown));
    let events = outcome_unknown_events(&actions);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].fields.contains(&("hook", true.into())));
    assert!(
        events[0]
            .fields
            .contains(&("request", sibling.0.to_string().into())),
        "{events:?}"
    );
}

/// The journal names a source only when no engine-owned source exists. The
/// sibling's loss is recorded as that source even without a hook, so the
/// journal does not name the refused root, and the loss stays unpublished.
#[test]
fn without_a_hook_a_sibling_loss_stays_unpublished_as_before() {
    let (mut engine, sibling, root) = sent::<false>();
    engine.handle(
        3.,
        Event::HttpFailed {
            request: sibling,
            error: "connection reset",
        },
    );
    prepared_actions(&mut engine, 3.);
    let actions = reply(&mut engine, root, 400, 4.);
    assert_eq!(terminal(&actions), Some(Outcome::Unknown));
    let events = outcome_unknown_events(&actions);
    assert!(events.is_empty(), "{events:?}");
}

/// An unproven sibling reply is engine-owned uncertainty too. The root was
/// refused and its resend is held unreleased (never prepared) when that reply
/// seals the command, so the journal could name the root; without a hook the
/// engine-owned source must win and stay unpublished.
#[test]
fn without_a_hook_an_unproven_sibling_reply_stays_unpublished() {
    let (mut engine, sibling, root) = sent::<false>();
    engine.handle(
        3.,
        Event::HttpResponse {
            request: root,
            response: Response {
                status: 400,
                headers: "",
                body: "{}",
            },
        },
    );
    // The resend's preparation is never answered, so it is never released.
    let held: Vec<_> = engine.drain_actions().collect();
    assert!(
        held.iter()
            .any(|action| matches!(action, Action::ManagedHttp(_))),
        "the resend awaits preparation: {held:?}"
    );
    assert!(!held.iter().any(|action| matches!(action, Action::Http(_))));
    let actions = reply(&mut engine, sibling, 503, 4.);
    assert_eq!(terminal(&actions), Some(Outcome::Unknown));
    let events = outcome_unknown_events(&actions);
    assert!(events.is_empty(), "{events:?}");
}

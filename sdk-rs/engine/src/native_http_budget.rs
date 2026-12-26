//! Native host accounting metadata; it grants no signing or dispatch authority.
use super::*;
use crate::request_budget::RequestClass;

impl IoCore {
    pub(super) fn budget_write_owned(&self) -> bool {
        self.request_contexts.dispatch.map_or_else(
            || {
                self.http_delivery
                    .as_ref()
                    .map_or(self.budget_write_delivery, |delivery| {
                        match delivery.context.owner() {
                            crate::request_context::Owner::Background { .. } => {
                                self.budget_write_delivery
                            }
                            owner => self.request_contexts.write_owned(owner),
                        }
                    })
            },
            |(_, intent)| {
                !self.request_contexts.budget_read_only_dispatch
                    && intent != crate::classify::Intent::Read
            },
        )
    }
}

impl<V: Venue> Engine<V> {
    /// Legacy POST reads and GET prerequisites use their command ancestry, not HTTP method.
    pub fn legacy_http_budget_class(&self, request: RequestId, url: &str) -> RequestClass {
        if self.io.pending.get(&request).is_some_and(|pending| {
            self.venue
                .http_budget_write_owned(&pending.value)
                .unwrap_or(pending.budget_write_owned)
        }) {
            RequestClass::OrderWrite
        } else {
            RequestClass::legacy(Method::Get, url)
        }
    }

    /// A budget refusal before legacy HTTP preparation is a typed pre-send fact.
    pub fn legacy_http_budget_refused(&mut self, now: f64, request: RequestId, message: &str) {
        self.legacy_http_not_sent(
            now,
            request,
            crate::request_context::Error::Invalid,
            VenueError::new(message).kind(ErrorKind::RateLimited),
        );
    }

    /// The host refused this request before handing any of it to a socket, after its release
    /// claim if it is managed. A write settles as `notSent` with `error`. Call it only on
    /// proof: a send that began, or may have, is `Event::HttpFailed`. A read, a member of a
    /// claimed group and a write already answered or settled here take that path too.
    pub fn http_not_sent(
        &mut self,
        now: f64,
        request: RequestId,
        reason: crate::request_context::Error,
        error: VenueError,
    ) {
        self.assert_live();
        if let Some(preparation) = self.withdraw_release(request) {
            self.http_preparation_failed(now, preparation, reason, error);
        } else if self.io.core.managed_http.contains_key(&request)
            || self.http_write_commands(request).is_empty()
        {
            let error = &error.message;
            self.handle(now, Event::HttpFailed { request, error });
        } else {
            self.legacy_http_not_sent(now, request, reason, error);
        }
    }

    /// The host proved this unmanaged request never reached the transport.
    pub fn legacy_http_not_sent(
        &mut self,
        now: f64,
        request: RequestId,
        reason: crate::request_context::Error,
        error: VenueError,
    ) {
        self.assert_live();
        if self.io.core.managed_http.contains_key(&request) {
            return;
        }
        let Some(pending) = self.io.pending.remove(&request) else {
            return;
        };
        self.io.core.dispatch_now = now;
        #[cfg(feature = "order-locks")]
        self.io.core.order_read_tokens.remove(&request);
        self.io.core.streams.remove(&request);
        self.io.core.incoming.remove(&request);
        if let Some(signing) = self.io.core.signing.remove_request(request)
            && signing.timer.0 != 0
        {
            self.io.core.actions.push(Action::ClearTimer {
                timer: signing.timer,
            });
        }
        let previous = std::mem::replace(
            &mut self.io.core.budget_write_delivery,
            pending.budget_write_owned,
        );
        self.begin_event_scope();
        Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        }
        .with_startup_delivery(pending.startup, |cx| {
            let mut error = error.outcome(crate::Outcome::NotSent);
            error.kind.get_or_insert(reason.kind());
            cx.io
                .core
                .startup_causes
                .failed(&mut cx.io.core.startup_delivery, &error, true);
            self.venue
                .on_http_preparation_failed(cx, pending.value, reason, error);
        });
        self.io.core.budget_write_delivery = previous;
        self.finish_event_scope(now);
        self.sweep_executions(now);
        self.flush_preflight_readiness(now);
        if self.venue.cancel_needs_stored_order() {
            self.release_held(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::Book;

    #[derive(Default)]
    struct Legacy {
        timer: Option<TimerId>,
        refused: Option<VenueError>,
        deferred: bool,
        managed_timer: bool,
        refusal_continuation: bool,
    }
    fn issue(cx: &mut Cx<'_, ()>, method: Method) {
        cx.request(
            method,
            "https://venue.test/private/read".into(),
            vec![],
            None,
            (),
        );
    }
    impl Venue for Legacy {
        type Pending = ();
        fn start(&mut self, _: &mut Cx<'_, ()>) {}
        fn on_command(&mut self, cx: &mut Cx<'_, ()>, _: Command) {
            issue(cx, Method::Post);
        }
        fn on_venue_action(&mut self, cx: &mut Cx<'_, ()>, _: CommandId, _: VenueAction) {
            issue(cx, Method::Post);
        }
        fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
        fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
        fn on_timer(&mut self, cx: &mut Cx<'_, ()>, _: TimerId) {
            if self.managed_timer {
                let context = cx
                    .http_context(
                        crate::request_context::Scope::Background,
                        crate::request_context::Policy {
                            operation: crate::request_context::Operation::Read,
                            credential: None,
                            timeout_ms: 20_000,
                            pacing: None,
                            retry: crate::request_context::RetryPolicy::Never,
                        },
                    )
                    .unwrap();
                cx.request_managed(
                    context,
                    None,
                    Method::Get,
                    "https://venue.test/prerequisite".into(),
                    None,
                    (),
                )
                .unwrap();
            } else {
                issue(cx, Method::Get);
            }
        }
        fn on_response(&mut self, cx: &mut Cx<'_, ()>, _: (), _: Response<'_>) {
            issue(cx, Method::Get);
            self.timer = Some(cx.set_timer(1.));
        }
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {
            panic!("typed refusal lost");
        }
        fn finish_deferred_commands(&mut self, cx: &mut Cx<'_, ()>) {
            if std::mem::take(&mut self.deferred) {
                issue(cx, Method::Get);
            }
        }
        fn on_sign_error(&mut self, cx: &mut Cx<'_, ()>, _: (), error: VenueError) {
            if self.refusal_continuation {
                issue(cx, Method::Get);
                return;
            }
            self.refused = Some(error.clone());
            cx.fail(7, error);
        }
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }
    fn read() -> Command {
        Command::FetchCandles {
            command: 7,
            symbol: "BTCUSD".into(),
            interval: Interval::M1,
            limit: Some(2),
            from_ms: None,
            to_ms: None,
        }
    }
    fn request(e: &mut Engine<Legacy>) -> HttpRequest {
        e.drain_actions()
            .find_map(|action| match action {
                Action::Http(request) => Some(request),
                _ => None,
            })
            .unwrap()
    }
    #[test]
    fn legacy_host_budget_tracks_post_reads_write_readbacks_and_timers() {
        for (command, write) in [
            (
                Command::CancelOrders {
                    command: 7,
                    ids: vec!["order".into()],
                },
                true,
            ),
            (read(), false),
            (
                Command::Venue {
                    command: 7,
                    action: VenueAction::FetchClosedPositions {
                        symbol: None,
                        from_ms: None,
                        to_ms: None,
                    },
                },
                false,
            ),
        ] {
            let mut e = crate::test_support::seeded_engine(Legacy::default());
            e.start(0.);
            e.handle(1., Event::Command(command));
            let first = request(&mut e);
            assert_eq!(first.method, Method::Post);
            let expected = if write {
                RequestClass::OrderWrite
            } else {
                RequestClass::Read
            };
            assert_eq!(e.legacy_http_budget_class(first.id, &first.url), expected);
            e.handle(
                2.,
                Event::HttpResponse {
                    request: first.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "{}",
                    },
                },
            );
            let next = request(&mut e);
            assert_eq!(next.method, Method::Get);
            assert_eq!(e.legacy_http_budget_class(next.id, &next.url), expected);
            e.handle(
                3.,
                Event::TimerFired {
                    timer: e.venue.timer.unwrap(),
                },
            );
            let timed = request(&mut e);
            assert_eq!(e.legacy_http_budget_class(timed.id, &timed.url), expected);
            assert!(e.io.core.timers.is_empty());
        }
    }
    #[test]
    fn legacy_host_budget_refusal_is_typed_not_sent_and_retires_pending_once() {
        let mut e = crate::test_support::seeded_engine(Legacy::default());
        e.start(0.);
        e.handle(1., Event::Command(read()));
        let request = request(&mut e);
        e.legacy_http_budget_refused(2., request.id, "Allowance reached. Try again shortly.");
        let error = e.venue.refused.as_ref().unwrap();
        assert_eq!(error.kind, Some(ErrorKind::RateLimited));
        assert_eq!(error.outcome, Some(crate::Outcome::NotSent));
        assert!(!e.io.pending.contains_key(&request.id));
        assert!(!e.io.core.streams.contains_key(&request.id));
        assert_eq!(
            e.drain_actions()
                .filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, .. })))
                .count(),
            1
        );
        e.legacy_http_budget_refused(3., request.id, "duplicate");
        assert_eq!(e.drain_actions().count(), 0);
    }

    #[test]
    fn background_preparation_failure_keeps_captured_budget_ownership() {
        for write in [false, true] {
            let mut e = crate::test_support::seeded_engine(Legacy::default());
            e.start(0.);
            e.handle(
                1.,
                Event::Command(if write {
                    Command::CancelOrders {
                        command: 7,
                        ids: vec!["order".into()],
                    }
                } else {
                    read()
                }),
            );
            let first = request(&mut e);
            e.handle(
                2.,
                Event::HttpResponse {
                    request: first.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "{}",
                    },
                },
            );
            let _ = request(&mut e);
            e.venue.managed_timer = true;
            e.venue.refusal_continuation = true;
            e.handle(
                3.,
                Event::TimerFired {
                    timer: e.venue.timer.unwrap(),
                },
            );
            e.prepare_dispatch(3.);
            let token = e
                .drain_actions()
                .find_map(|a| match a {
                    Action::ManagedHttp(a) => match *a {
                        crate::request_context::HttpAction::Prepare { preparation, .. } => {
                            Some(preparation)
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap();
            assert_eq!(e.http_request_write_owned(token), write);
            e.http_preparation_failed(
                4.,
                token,
                crate::request_context::Error::Invalid,
                VenueError::new("route unavailable").kind(ErrorKind::Network),
            );
            let next = request(&mut e);
            assert_eq!(
                e.legacy_http_budget_class(next.id, &next.url),
                if write {
                    RequestClass::OrderWrite
                } else {
                    RequestClass::Read
                }
            );
        }
    }

    #[test]
    fn background_response_keeps_captured_budget_ownership_for_reads_and_timers() {
        for write in [false, true] {
            let mut e = crate::test_support::seeded_engine(Legacy::default());
            e.start(0.);
            let command = if write {
                Command::CancelOrders {
                    command: 7,
                    ids: vec!["order".into()],
                }
            } else {
                read()
            };
            e.handle(1., Event::Command(command));
            let first = request(&mut e);
            e.handle(
                2.,
                Event::HttpResponse {
                    request: first.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "{}",
                    },
                },
            );
            let _ = request(&mut e);
            e.venue.managed_timer = true;
            e.handle(
                3.,
                Event::TimerFired {
                    timer: e.venue.timer.unwrap(),
                },
            );
            let managed = crate::test_support::prepared_actions(&mut e, 3.)
                .into_iter()
                .find_map(|a| match a {
                    Action::Http(r) => Some(r),
                    _ => None,
                })
                .unwrap();
            let expected = if write {
                RequestClass::OrderWrite
            } else {
                RequestClass::Read
            };
            assert_eq!(
                e.legacy_http_budget_class(managed.id, &managed.url),
                expected
            );
            e.handle(
                4.,
                Event::HttpResponse {
                    request: managed.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "{}",
                    },
                },
            );
            let next = request(&mut e);
            assert_eq!(e.legacy_http_budget_class(next.id, &next.url), expected);
            e.handle(
                5.,
                Event::TimerFired {
                    timer: e.venue.timer.unwrap(),
                },
            );
            e.prepare_dispatch(5.);
            let token = e
                .drain_actions()
                .find_map(|a| match a {
                    Action::ManagedHttp(a) => match *a {
                        crate::request_context::HttpAction::Prepare { preparation, .. } => {
                            Some(preparation)
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap();
            assert_eq!(e.http_request_write_owned(token), write);
        }
    }

    #[test]
    fn host_budget_separates_deferred_reads_and_keeps_managed_timer_prerequisites() {
        let mut e = crate::test_support::seeded_engine(Legacy::default());
        e.start(0.);
        e.handle(
            1.,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["order".into()],
            }),
        );
        let first = request(&mut e);
        e.venue.deferred = true;
        e.handle(
            2.,
            Event::HttpResponse {
                request: first.id,
                response: Response {
                    status: 200,
                    headers: "",
                    body: "{}",
                },
            },
        );
        let requests: Vec<_> = e
            .drain_actions()
            .filter_map(|a| match a {
                Action::Http(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            e.legacy_http_budget_class(requests[0].id, &requests[0].url),
            RequestClass::OrderWrite
        );
        assert_eq!(
            e.legacy_http_budget_class(requests[1].id, &requests[1].url),
            RequestClass::Read
        );
        e.venue.managed_timer = true;
        e.handle(
            3.,
            Event::TimerFired {
                timer: e.venue.timer.unwrap(),
            },
        );
        e.prepare_dispatch(3.);
        let token = e
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    crate::request_context::HttpAction::Prepare { preparation, .. } => {
                        Some(preparation)
                    }
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        assert!(e.http_request_write_owned(token));
    }
}

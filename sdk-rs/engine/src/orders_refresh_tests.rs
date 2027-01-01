//! A data source's bounded orders refresh (docs/plans/RUST_FRAME_FED_READ_COVER.md
//! §5.2): per account at most one refresh read in flight and one pending
//! follow-up; only a read sent after an ask answers it.
use crate::book::Book;
use crate::engine::{Action, Command, Cx, Engine, Event, Venue, VenueAction};
use crate::order_read_cover::OrderReadScope;
use crate::request_context::{Operation, Policy, RetryPolicy, Scope};
use crate::{Method, RequestId, Response, SocketId, TimerId};

#[derive(Default)]
struct Source {
    refreshes: bool,
    symbols_only: bool,
    /// Symbols this source cannot read orders for.
    unreadable: Vec<&'static str>,
    /// Sends its own orders read at start, as a venue's startup census does.
    startup_read: bool,
    /// The account scope keys (one read each); empty: one key, "all".
    keys: Vec<&'static str>,
    /// Symbols the stream changes after each read goes out, so it refuses them.
    refuse: Vec<&'static str>,
    /// The key of each read out.
    out: Vec<&'static str>,
    /// The scope of each read the engine asked for.
    reads: Vec<Option<Vec<String>>>,
}

impl Venue for Source {
    type Pending = ();
    fn start(&mut self, cx: &mut Cx<'_, ()>) {
        if std::mem::take(&mut self.startup_read) {
            self.read(cx);
        }
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, cx: &mut Cx<'_, ()>, _: (), _: Response<'_>) {
        let keys = if self.keys.is_empty() {
            vec!["all"]
        } else {
            self.keys.clone()
        };
        let key = if self.out.is_empty() {
            keys[0]
        } else {
            self.out.remove(0)
        };
        for symbol in &self.refuse {
            cx.store.upsert_order(row(symbol));
        }
        let scope = OrderReadScope::Account {
            key,
            account: &keys,
        };
        let rows = cx.store.orders().to_vec();
        cx.commit_orders_read(scope, |_| true, rows, &[]);
    }
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
    fn refreshes_orders(&self) -> bool {
        self.refreshes
    }
    fn refreshes_orders_symbol(&self, symbol: &str) -> bool {
        !self.unreadable.contains(&symbol)
    }
    fn refreshes_account_orders(&self) -> bool {
        self.refreshes && !self.symbols_only
    }
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, ()>, symbols: Option<&[String]>) {
        self.reads.push(symbols.map(<[String]>::to_vec));
        let keys = if self.keys.is_empty() {
            vec!["all"]
        } else {
            self.keys.clone()
        };
        for key in keys {
            self.out.push(key);
            self.read(cx);
        }
    }
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

impl Source {
    fn read(&mut self, cx: &mut Cx<'_, ()>) {
        let context = cx
            .http_context(
                Scope::Background,
                Policy {
                    operation: Operation::Read,
                    credential: None,
                    timeout_ms: 20_000,
                    pacing: None,
                    retry: RetryPolicy::Never,
                },
            )
            .expect("background read");
        let _ = cx.request_managed(
            context,
            None,
            Method::Get,
            "https://source.test/orders".into(),
            None,
            (),
        );
    }
}

/// A resting order on `symbol`, as the stream would insert it.
fn row(symbol: &str) -> crate::model::Order {
    crate::model::Order {
        id: format!("{symbol}-streamed"),
        parent_id: None,
        status: crate::model::OrderStatus::Open,
        symbol: symbol.into(),
        kind: crate::model::OrderType::Limit,
        side: crate::model::OrderSide::Buy,
        price: 1.,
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
    }
}

struct Harness {
    engine: Engine<Source>,
    requests: Vec<RequestId>,
    timers: Vec<(TimerId, f64)>,
    done: Vec<u32>,
}

impl Harness {
    fn new(refreshes: bool) -> Self {
        Self::with(Source {
            refreshes,
            ..Source::default()
        })
    }

    fn with_startup_read() -> Self {
        Self::with(Source {
            refreshes: true,
            startup_read: true,
            ..Source::default()
        })
    }

    fn with(source: Source) -> Self {
        let mut engine = crate::test_support::seeded_engine(source);
        engine.start(0.);
        let mut harness = Self {
            engine,
            requests: Vec::new(),
            timers: Vec::new(),
            done: Vec::new(),
        };
        harness.collect(0.);
        harness
    }

    fn collect(&mut self, now: f64) {
        for action in crate::test_support::prepared_actions(&mut self.engine, now) {
            match action {
                Action::Http(request) => self.requests.push(request.id),
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                Action::Notice(crate::Notice::CommandDone { command, .. }) => {
                    self.done.push(command)
                }
                _ => {}
            }
        }
    }

    fn ask(&mut self, now: f64, command: u32, symbols: Option<&[&str]>) {
        let symbols = symbols.map(|s| s.iter().map(|&s| s.to_owned()).collect());
        self.engine.handle(
            now,
            Event::Command(Command::Venue {
                command,
                action: VenueAction::RefreshOrders { symbols },
            }),
        );
        self.collect(now);
    }

    fn answer(&mut self, now: f64, request: RequestId) {
        self.engine.handle(
            now,
            Event::HttpResponse {
                request,
                response: Response {
                    status: 200,
                    headers: "",
                    body: "[]",
                },
            },
        );
        self.collect(now);
    }

    /// Fire every timer due by `until`, in order.
    fn advance(&mut self, until: f64) {
        loop {
            self.timers.sort_by(|a, b| a.1.total_cmp(&b.1));
            let Some(&(timer, at)) = self.timers.first().filter(|(_, at)| *at <= until) else {
                return;
            };
            self.timers.remove(0);
            self.engine.handle(at, Event::TimerFired { timer });
            self.collect(at);
        }
    }

    fn reads(&self) -> &[Option<Vec<String>>] {
        &self.engine.venue.reads
    }
}

#[test]
fn an_ask_starts_one_read_and_answers_at_once() {
    let mut h = Harness::new(true);
    h.ask(1., 7, Some(&["BTCUSDT"]));
    assert_eq!(h.reads(), [Some(vec!["BTCUSDT".to_owned()])]);
    assert_eq!(h.requests.len(), 1);
    assert_eq!(h.done, [7], "the ask itself answers at once");
}

/// H7: asks while a read is out start nothing; when it lands, one follow-up
/// covers every ask it could not answer, with their symbols merged.
#[test]
fn asks_during_a_read_merge_into_one_follow_up() {
    let mut h = Harness::new(true);
    h.ask(1., 7, Some(&["BTCUSDT"]));
    h.ask(2., 8, Some(&["ETHUSDT"]));
    h.ask(3., 9, Some(&["BTCUSDT"]));
    assert_eq!(h.requests.len(), 1, "H7: no read while one is out");
    let first = h.requests[0];
    h.answer(4., first);
    assert_eq!(
        h.reads()[1..],
        [Some(vec!["ETHUSDT".to_owned(), "BTCUSDT".to_owned()])]
    );
    assert_eq!(h.requests.len(), 2, "exactly one follow-up");
    let follow_up = h.requests[1];
    h.answer(5., follow_up);
    assert_eq!(h.requests.len(), 2, "nothing more is owed");
}

#[test]
fn an_account_wide_ask_absorbs_symbol_asks() {
    let mut h = Harness::new(true);
    h.ask(1., 7, Some(&["BTCUSDT"]));
    h.ask(2., 8, None);
    h.ask(3., 9, Some(&["ETHUSDT"]));
    let first = h.requests[0];
    h.answer(4., first);
    assert_eq!(h.reads()[1..], [None]);
}

/// H3: a read released before an ask can never answer it.
#[test]
fn a_read_released_before_the_ask_cannot_answer_it() {
    let mut h = Harness::with_startup_read();
    let startup = h.requests[0];
    h.ask(1., 7, None);
    assert_eq!(h.requests.len(), 2, "the ask's own read");
    let asked = h.requests[1];
    h.answer(2., startup);
    h.ask(3., 8, None);
    assert_eq!(
        h.requests.len(),
        2,
        "the startup read did not answer ask 7, so its read is still the one out"
    );
    // The startup read committed after the ask's read went out, so the scope
    // refuses that read whole: it answers nothing, and one follow-up for both
    // asks waits its 2 s from that read's send.
    h.answer(4., asked);
    assert_eq!(h.requests.len(), 2, "no follow-up straight away");
    h.advance(1. + crate::frame_fed::REFRESH_FOLLOW_UP_MS);
    assert_eq!(h.requests.len(), 3, "one follow-up, at its time");
    let follow_up = h.requests[2];
    h.answer(3_100., follow_up);
    assert_eq!(h.requests.len(), 3, "it answers both asks");
}

/// An account read lands only once every scope key has: one key alone frees
/// no slot, so a new ask starts nothing until the others land (H7).
#[test]
fn an_account_read_frees_its_slot_only_when_every_key_lands() {
    let mut h = Harness::with(Source {
        refreshes: true,
        keys: vec!["linear", "inverse"],
        ..Source::default()
    });
    h.ask(1., 7, None);
    assert_eq!(h.requests.len(), 2, "one read per key");
    let (linear, inverse) = (h.requests[0], h.requests[1]);
    h.answer(2., linear);
    h.ask(3., 8, None);
    assert_eq!(h.requests.len(), 2, "inverse is still out");
    h.answer(4., inverse);
    assert_eq!(h.requests.len(), 4, "now ask 8's follow-up");
}

/// A partially refused account census cannot prove its requested scope.
/// Retry that scope no sooner than 2 s after the read went out.
#[test]
fn a_refused_symbol_is_asked_again_after_its_wait() {
    let mut h = Harness::with(Source {
        refreshes: true,
        refuse: vec!["BTCUSDT"],
        ..Source::default()
    });
    h.ask(1., 7, Some(&["BTCUSDT", "ETHUSDT"]));
    let first = h.requests[0];
    h.answer(2., first);
    assert_eq!(h.requests.len(), 1, "the follow-up waits");
    h.advance(1. + crate::frame_fed::REFRESH_FOLLOW_UP_MS - 1.);
    assert_eq!(h.requests.len(), 1);
    h.advance(1. + crate::frame_fed::REFRESH_FOLLOW_UP_MS);
    assert_eq!(
        h.reads()[1],
        Some(vec!["BTCUSDT".to_owned(), "ETHUSDT".to_owned()]),
        "the account census did not prove the requested scope"
    );
    h.engine.venue.refuse.clear();
    let second = h.requests[1];
    h.answer(3_100., second);
    h.advance(10_000.);
    assert_eq!(h.requests.len(), 2, "answered: nothing more");
}

/// A read that never lands frees its slot at its deadline and is retried
/// once; after that only a new ask starts another.
#[test]
fn a_lost_refresh_read_is_retried_once() {
    let mut h = Harness::new(true);
    h.ask(1., 7, Some(&["BTCUSDT"]));
    h.advance(1. + crate::engine::ORDERS_REFRESH_DEADLINE_MS);
    assert_eq!(h.requests.len(), 2, "one retry");
    assert_eq!(
        h.reads()[1],
        Some(vec!["BTCUSDT".to_owned()]),
        "the same symbols"
    );
    h.advance(1. + 3. * crate::engine::ORDERS_REFRESH_DEADLINE_MS);
    assert_eq!(h.requests.len(), 2, "retried once only");
    h.ask(200_000., 8, None);
    assert_eq!(h.requests.len(), 3, "a new ask starts again");
}

#[test]
fn a_source_that_cannot_refresh_answers_and_reads_nothing() {
    let mut h = Harness::new(false);
    h.ask(1., 7, None);
    assert!(h.requests.is_empty());
    assert_eq!(h.done, [7]);
}

fn release_one(
    engine: &mut Engine<Source>,
    preparation: crate::request_context::Preparation,
    now: f64,
) -> RequestId {
    use crate::request_context::{Claim, HttpAction, Prepared};
    let request = preparation.attempt().request;
    assert!(engine.http_preparation_pending(preparation));
    engine.http_prepared(
        now,
        preparation,
        Prepared {
            id: request.0,
            expires_at: None,
        },
    );
    let binds: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Bind {
                    preparation: p,
                    permit,
                    request: r,
                } => {
                    assert_eq!(p, preparation);
                    assert_eq!(r.id, request);
                    Some(permit)
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(binds.len(), 1);
    assert!(matches!(
        engine.claim_http(now, binds[0]),
        Ok(Claim::Released(_))
    ));
    engine.drain_actions().for_each(drop);
    request
}
fn mixed_category_release_epochs(all_after_ask: bool) {
    use crate::request_context::HttpAction;
    let mut engine = crate::test_support::seeded_engine(Source {
        refreshes: true,
        keys: vec!["linear", "inverse"],
        ..Source::default()
    });
    engine.start(0.);
    engine.drain_actions().for_each(drop);
    let ask = |command| {
        Event::Command(Command::Venue {
            command,
            action: VenueAction::RefreshOrders { symbols: None },
        })
    };
    engine.handle(1000., ask(90));
    engine.prepare_dispatch(1000.);
    let preparations: Vec<_> = engine
        .drain_actions()
        .filter_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Prepare { preparation, .. } => Some(preparation),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(preparations.len(), 2);
    if all_after_ask {
        engine.handle(1500., ask(91));
        engine.drain_actions().for_each(drop);
    }
    let first = release_one(&mut engine, preparations[0], 1600.);
    if !all_after_ask {
        engine.handle(2000., ask(91));
        engine.drain_actions().for_each(drop);
    }
    let second = release_one(&mut engine, preparations[1], 3000.);
    assert_eq!(engine.venue.reads.len(), 1, "only first batch is out");
    for request in [first, second] {
        engine.handle(
            4000.,
            Event::HttpResponse {
                request,
                response: Response {
                    status: 200,
                    headers: "",
                    body: "[]",
                },
            },
        );
        crate::test_support::prepared_actions(&mut engine, 4000.);
    }
    assert_eq!(
        engine.venue.reads.len(),
        if all_after_ask { 1 } else { 2 },
        "H3: completion of later-claimed inverse cannot answer the ask on behalf of linear released before that ask"
    );
}
#[test]
fn the_last_category_epoch_cannot_answer_for_an_older_category() {
    mixed_category_release_epochs(false);
}
#[test]
fn every_category_claimed_after_the_ask_can_answer_it() {
    mixed_category_release_epochs(true);
}

#[test]
fn a_late_released_symbol_read_does_not_answer_another_symbols_ask() {
    let mut refresh = super::OrdersRefresh::default();
    refresh.ask(1, Some(vec!["BTC".into()]));
    assert_eq!(refresh.start(0.), Some(Some(vec!["BTC".into()])));
    refresh.ask(2, Some(vec!["ETH".into()]));
    assert_eq!(
        refresh.landed(
            2,
            1.,
            OrderReadScope::Symbols(&["BTC"]),
            Some(&[]),
            &[],
            &|_| 0
        ),
        None
    );
    assert_eq!(refresh.start(2.), Some(Some(vec!["ETH".into()])));
}

#[test]
fn a_symbol_only_source_refuses_an_account_token_but_accepts_a_symbol_token() {
    let mut h = Harness::with(Source {
        refreshes: true,
        symbols_only: true,
        ..Source::default()
    });
    let ask = |command, symbols| {
        Event::Command(Command::Venue {
            command,
            action: VenueAction::RefreshOrdersWithToken {
                symbols,
                token: format!("01234567-89ab-4def-8123-456789abcdef-{command:012x}"),
            },
        })
    };
    h.engine.handle(1., ask(7, None));
    assert!(h.engine.drain_actions().any(|action| matches!(
        action,
        Action::Notice(crate::Notice::CommandFailed { command: 7, .. })
    )));
    assert!(h.reads().is_empty());

    h.engine.handle(2., ask(8, Some(vec!["BTC".into()])));
    h.collect(2.);
    assert_eq!(h.done, vec![8]);
    assert_eq!(h.reads(), &[Some(vec!["BTC".into()])]);
}

#[test]
fn a_token_refresh_leaves_out_what_the_source_cannot_read_and_reads_the_rest() {
    let mut h = Harness::with(Source {
        refreshes: true,
        unreadable: vec!["GONE", "LOST"],
        ..Source::default()
    });
    let ask = |command, symbols: &[&str]| {
        Event::Command(Command::Venue {
            command,
            action: VenueAction::RefreshOrdersWithToken {
                symbols: Some(symbols.iter().map(|&symbol| symbol.into()).collect()),
                token: format!("01234567-89ab-4def-8123-456789abcdef-{command:012x}"),
            },
        })
    };
    h.engine.handle(1., ask(7, &["GONE", "BTC", "LOST"]));
    h.collect(1.);
    assert_eq!(h.done, vec![7]);
    assert_eq!(h.reads(), &[Some(vec!["BTC".into()])]);

    h.engine.handle(2., ask(8, &["GONE", "LOST"]));
    assert!(h.engine.drain_actions().any(|action| matches!(
        action,
        Action::Notice(crate::Notice::CommandFailed { command: 8, .. })
    )));
    assert_eq!(h.reads().len(), 1);
}

#[test]
fn an_interleaved_mutation_keeps_the_account_census_owed() {
    let mut refresh = super::OrdersRefresh::default();
    refresh.ask(1, None);
    assert_eq!(refresh.start(0.), Some(None));
    refresh.ask(2, None);
    let account = &["linear", "inverse"];
    let linear = OrderReadScope::Account {
        key: "linear",
        account,
    };
    let inverse = OrderReadScope::Account {
        key: "inverse",
        account,
    };
    assert_eq!(refresh.landed(2, 1., linear, Some(&[]), &[], &|_| 0), None);
    assert_eq!(
        refresh.landed(2, 2., inverse, Some(&[]), &[], &|_| 1),
        Some((None, 1. + crate::frame_fed::REFRESH_FOLLOW_UP_MS))
    );
    assert!(!refresh.pending.is_empty());
    let retry = 1. + crate::frame_fed::REFRESH_FOLLOW_UP_MS;
    refresh.demand(3, None, retry);
    assert_eq!(refresh.start(retry), Some(None));
    assert_eq!(
        refresh.landed(3, retry, linear, Some(&[]), &[], &|_| 1),
        None
    );
    assert_eq!(
        refresh.landed(3, retry, inverse, Some(&[]), &[], &|_| 2),
        None
    );
    assert!(
        !refresh.pending.is_empty(),
        "the newer ask still owns its allowance"
    );
    assert!(refresh.in_flight.is_none());
}

#[test]
fn a_mutated_symbol_is_owed_without_retrying_the_other_symbol() {
    let mut refresh = super::OrdersRefresh::default();
    let asked = vec!["BTC".into(), "ETH".into()];
    refresh.ask(1, Some(asked.clone()));
    assert_eq!(refresh.start(0.), Some(Some(asked.clone())));
    assert_eq!(
        refresh.landed(
            1,
            1.,
            OrderReadScope::Symbols(&["BTC"]),
            Some(&[]),
            &[],
            &|_| 0
        ),
        None
    );
    assert_eq!(
        refresh.landed(
            1,
            2.,
            OrderReadScope::Symbols(&["ETH"]),
            Some(&[]),
            &[],
            &|_| 1
        ),
        Some((
            Some(vec!["BTC".into()]),
            1. + crate::frame_fed::REFRESH_FOLLOW_UP_MS
        ))
    );
}

#[test]
fn a_partial_account_refusal_leaves_the_requested_symbol_owed() {
    let mut refresh = super::OrdersRefresh::default();
    let asked = vec!["BTC".into()];
    refresh.ask(1, Some(asked.clone()));
    assert_eq!(refresh.start(0.), Some(Some(asked.clone())));
    let account = &["linear", "inverse"];
    let linear = OrderReadScope::Account {
        key: "linear",
        account,
    };
    let inverse = OrderReadScope::Account {
        key: "inverse",
        account,
    };
    assert_eq!(refresh.landed(1, 1., linear, Some(&[]), &[], &|_| 0), None);
    assert_eq!(
        refresh.landed(1, 2., inverse, Some(&["ETH".into()]), &[], &|_| 0),
        Some((Some(asked), 1. + crate::frame_fed::REFRESH_FOLLOW_UP_MS))
    );
}

#[test]
fn repeated_explicit_census_refusals_retry_only_once() {
    for refused in [None, Some(&["ETH".to_owned()][..])] {
        let mut refresh = super::OrdersRefresh::default();
        let asked = Some(vec!["BTC".into()]);
        refresh.ask(1, asked.clone());
        assert_eq!(refresh.start(0.), Some(asked.clone()));
        let account = OrderReadScope::Account {
            key: "all",
            account: &["all"],
        };
        let (owed, retry) = refresh
            .landed(1, 1., account, refused, &[], &|_| 0)
            .unwrap();
        assert_eq!(owed, asked);
        refresh.demand(2, owed, retry);
        assert_eq!(refresh.start(retry), Some(asked));
        assert_eq!(
            refresh.landed(2, retry, account, refused, &[], &|_| 0),
            None
        );
        assert!(refresh.start(retry + 10_000.).is_none());
    }
}

#[test]
fn an_older_refusal_keeps_a_newer_asks_retry_available() {
    let mut refresh = super::OrdersRefresh::default();
    let btc = Some(vec!["BTC".into()]);
    let eth = Some(vec!["ETH".into()]);
    let btc_scope = OrderReadScope::Symbols(&["BTC"]);
    let eth_scope = OrderReadScope::Symbols(&["ETH"]);
    refresh.ask(1, btc.clone());
    assert_eq!(refresh.start(0.), Some(btc.clone()));
    refresh.ask(2, eth.clone());
    let (owed, retry) = refresh.landed(1, 1., btc_scope, None, &[], &|_| 0).unwrap();
    assert_eq!(owed, btc);
    refresh.demand(3, owed, retry);
    assert_eq!(refresh.start(2.), Some(eth.clone()));
    let (owed, retry) = refresh
        .landed(3, 2., eth_scope, Some(&[]), &["ETH".to_owned()], &|_| 0)
        .unwrap();
    assert_eq!(owed, eth);
    refresh.demand(4, owed, retry);
    assert_eq!(
        refresh.start(retry),
        Some(Some(vec!["BTC".into(), "ETH".into()]))
    );
    assert_eq!(refresh.landed(4, retry, btc_scope, None, &[], &|_| 0), None);
    assert_eq!(refresh.landed(4, retry, eth_scope, None, &[], &|_| 0), None);
    assert!(refresh.start(retry + 10_000.).is_none());
}

#[test]
fn due_symbol_retry_runs_before_disjoint_fresh_work() {
    let mut refresh = super::OrdersRefresh::default();
    let btc = Some(vec!["BTC".into()]);
    let eth = Some(vec!["ETH".into()]);
    refresh.demand(1, btc.clone(), 100.);
    refresh.ask(2, eth.clone());
    assert_eq!(refresh.start(100.), Some(btc));
    assert_eq!(
        refresh.landed(
            2,
            100.,
            OrderReadScope::Symbols(&["BTC"]),
            None,
            &[],
            &|_| 0
        ),
        None
    );
    assert_eq!(refresh.start(101.), Some(eth));
    assert!(
        refresh
            .landed(
                2,
                101.,
                OrderReadScope::Symbols(&["ETH"]),
                None,
                &[],
                &|_| 0
            )
            .is_some()
    );
}

#[test]
fn disjoint_refusal_does_not_postpone_an_already_due_retry() {
    let mut refresh = super::OrdersRefresh::default();
    let btc = Some(vec!["BTC".into()]);
    let eth = Some(vec!["ETH".into()]);
    refresh.demand(1, btc.clone(), 100.);
    refresh.demand(2, eth.clone(), 200.);
    assert_eq!(refresh.start(101.), Some(btc));
    assert_eq!(
        refresh.landed(
            2,
            101.,
            OrderReadScope::Symbols(&["BTC"]),
            Some(&[]),
            &[],
            &|_| 0
        ),
        None
    );
    assert_eq!(refresh.start(199.), None);
    assert_eq!(refresh.start(200.), Some(eth));
}

#[test]
fn a_partial_symbol_refusal_retries_only_the_unproven_symbol() {
    let mut refresh = super::OrdersRefresh::default();
    let btc = Some(vec!["BTC".into()]);
    let eth = Some(vec!["ETH".into()]);
    refresh.ask(1, Some(vec!["BTC".into(), "ETH".into()]));
    refresh.start(0.);
    let (owed, retry_at) = refresh
        .landed(
            1,
            1.,
            OrderReadScope::Symbols(&["BTC", "ETH"]),
            Some(&[]),
            &["ETH".into()],
            &|_| 0,
        )
        .unwrap();
    assert_eq!(owed, eth);
    refresh.demand(1, owed, retry_at);
    refresh.ask(2, btc.clone());
    assert_eq!(refresh.start(2.), Some(btc));
}

#[test]
fn a_partial_symbol_timeout_preserves_its_accepted_cover() {
    let mut refresh = super::OrdersRefresh::default();
    let btc = OrderReadScope::Symbols(&["BTC"]);
    refresh.ask(1, Some(vec!["BTC".into(), "ETH".into()]));
    refresh.start(0.);
    assert_eq!(refresh.landed(1, 1., btc, Some(&[]), &[], &|_| 1), None);
    let deadline = refresh.deadline().unwrap();
    refresh.expire(deadline, &|_| 1);
    assert_eq!(refresh.start(deadline), Some(Some(vec!["ETH".into()])));
}

#[test]
fn a_later_clean_commit_replaces_the_symbols_earlier_refusal() {
    let mut refresh = super::OrdersRefresh::default();
    let btc = OrderReadScope::Symbols(&["BTC"]);
    let eth = OrderReadScope::Symbols(&["ETH"]);
    refresh.ask(1, Some(vec!["BTC".into(), "ETH".into()]));
    refresh.start(0.);
    assert_eq!(refresh.landed(1, 1., btc, None, &[], &|_| 1), None);
    assert_eq!(refresh.landed(1, 2., btc, Some(&[]), &[], &|_| 2), None);
    assert_eq!(refresh.landed(1, 3., eth, Some(&[]), &[], &|_| 2), None);
    assert!(refresh.start(10_000.).is_none());
}

#[test]
fn a_grouped_commit_keeps_an_unproven_pending_symbol_owed() {
    let mut refresh = super::OrdersRefresh::default();
    let eth = Some(vec!["ETH".into()]);
    refresh.ask(1, Some(vec!["BTC".into()]));
    refresh.start(0.);
    refresh.ask(2, eth.clone());
    assert_eq!(
        refresh.landed(
            2,
            1.,
            OrderReadScope::Symbols(&["BTC", "ETH"]),
            Some(&[]),
            &["ETH".into()],
            &|_| 1,
        ),
        None
    );
    assert_eq!(refresh.start(2.), Some(eth));
}

#[test]
fn a_fresh_ask_can_read_before_its_older_retry_is_due() {
    let mut refresh = super::OrdersRefresh::default();
    let btc = Some(vec!["BTC".into()]);
    refresh.demand(1, btc.clone(), 100.);
    refresh.ask(2, btc.clone());
    assert_eq!(refresh.start(50.), Some(btc));
    assert_eq!(
        refresh.landed(
            2,
            50.,
            OrderReadScope::Symbols(&["BTC"]),
            Some(&[]),
            &[],
            &|_| 1,
        ),
        None
    );
    assert!(refresh.start(100.).is_none());
}

#[test]
fn a_fresh_disjoint_ask_does_not_release_an_older_cooled_scope() {
    let mut refresh = super::OrdersRefresh::default();
    let btc = Some(vec!["BTC".into()]);
    let eth = Some(vec!["ETH".into()]);
    refresh.ask(1, btc.clone());
    refresh.demand(2, btc.clone(), 100.);
    refresh.ask(3, eth.clone());
    assert_eq!(refresh.start(50.), Some(eth));
    assert_eq!(
        refresh.landed(
            3,
            50.,
            OrderReadScope::Symbols(&["ETH"]),
            Some(&[]),
            &[],
            &|_| 1
        ),
        None
    );
    assert_eq!(refresh.start(99.), None);
    assert_eq!(refresh.start(100.), Some(btc));
}

#[test]
fn overlapping_pending_scope_keeps_refused_symbol_on_cooldown() {
    let mut refresh = super::OrdersRefresh::default();
    let btc = Some(vec!["BTC".into()]);
    let both = Some(vec!["BTC".into(), "ETH".into()]);
    refresh.ask(1, both.clone());
    refresh.start(0.);
    refresh.ask(2, both);
    let (owed, deadline) = refresh
        .landed(
            2,
            1.,
            OrderReadScope::Symbols(&["BTC", "ETH"]),
            Some(&["BTC".into()]),
            &[],
            &|_| 1,
        )
        .unwrap();
    assert_eq!(owed, btc);
    refresh.demand(3, owed, deadline);
    assert_eq!(refresh.start(2.), None);
    refresh.ask(4, btc.clone());
    assert_eq!(refresh.start(3.), Some(btc));
}

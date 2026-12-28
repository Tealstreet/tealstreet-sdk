// `readPositions` over one full positions list: the same promises on every venue that reads
// it whole. A venue's test supplies its payloads and expands `fresh_positions_cases!`.
use safe_cex_engine::{
    Action, Command, Engine, ErrorKind, Event, HttpRequest, Notice, Outcome, Response,
    SocketChannel, SocketId, TimerId, Venue, VenueAction, VenueError,
};

pub struct Fixture {
    pub now: f64,
    /// What the positions read's URL contains, and no other request's does.
    pub path: &'static str,
    /// Wraps rows in the venue's positions answer.
    pub list: fn(&str) -> String,
    /// One open position on a listed market, its size and its stored symbol.
    pub row: &'static str,
    pub size: f64,
    pub symbol: &'static str,
    /// A closed row, which the answer must not call open.
    pub zero: &'static str,
    /// The other side of a hedged symbol, or none on a one-way venue.
    pub other_side: Option<&'static str>,
    pub malformed: &'static str,
    /// An owned row outside the catalogue, and the answer that must name it.
    pub unlisted: &'static str,
    pub unlisted_answer: &'static str,
    /// A live update to `streamed` contracts, newer than any answer here.
    pub stream: &'static str,
    pub streamed: f64,
    /// Sent by the venue once the private socket opens.
    pub welcome: &'static [&'static str],
    /// Any other request's headers and body.
    pub reply: fn(&str) -> (&'static str, String),
}

pub struct Driver<V: Venue> {
    pub engine: Engine<V>,
    pub fixture: Fixture,
    now: f64,
    http: Vec<(f64, HttpRequest)>,
    timers: Vec<(TimerId, f64)>,
    notices: Vec<Notice>,
    socket: Option<SocketId>,
}

impl<V: Venue> Driver<V> {
    pub fn new(engine: Engine<V>, fixture: Fixture) -> Self {
        let now = fixture.now;
        let mut driver = Self {
            engine,
            fixture,
            now,
            http: vec![],
            timers: vec![],
            notices: vec![],
            socket: None,
        };
        driver.engine.start(now);
        driver.collect();
        driver
    }
    /// Started, connected and loaded with `row`.
    pub fn started(engine: Engine<V>, fixture: Fixture) -> Self {
        let mut driver = Self::new(engine, fixture);
        let open = (driver.fixture.list)(driver.fixture.row);
        for _ in 0..20 {
            driver.others();
            if driver.out() > 0 {
                driver.answer(200, &open);
            }
        }
        assert!(driver.engine.store().loaded().positions);
        assert!(driver.engine.store().positions_complete());
        assert_eq!(driver.open(), driver.fixture.size);
        assert_eq!(driver.out(), 0, "nothing left in flight");
        driver
    }
    fn collect(&mut self) {
        let mut opened = None;
        for action in safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Http(request) => self.http.push((self.now, request)),
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                Action::Notice(notice) => self.notices.push(notice),
                Action::WsConnect {
                    socket,
                    channel: Some(SocketChannel::Private),
                    ..
                } => opened = Some(socket),
                _ => {}
            }
        }
        if let Some(socket) = opened {
            self.socket = Some(socket);
            self.event(Event::WsOpened { socket });
            for text in self.fixture.welcome {
                self.event(Event::WsMessage { socket, text });
            }
        }
    }
    fn event(&mut self, event: Event<'_>) {
        self.now += 1.0;
        self.engine.handle(self.now, event);
        self.collect();
    }
    fn respond(&mut self, request: &HttpRequest, status: u16, headers: &str, body: &str) {
        self.event(Event::HttpResponse {
            request: request.id,
            response: Response {
                status,
                headers,
                body,
            },
        });
    }
    /// Positions reads out now.
    pub fn out(&self) -> usize {
        let path = self.fixture.path;
        self.http
            .iter()
            .filter(|(_, r)| r.url.contains(path))
            .count()
    }
    /// Every other request out now, answered.
    pub fn others(&mut self) {
        let path = self.fixture.path;
        let all = std::mem::take(&mut self.http);
        let (positions, others): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|(_, r)| r.url.contains(path));
        self.http = positions;
        for (_, request) in others {
            let (headers, body) = (self.fixture.reply)(&request.url);
            self.respond(&request, 200, headers, &body);
        }
    }
    /// Answers the oldest positions read, then what else its round asked; returns when it was sent.
    pub fn answer(&mut self, status: u16, body: &str) -> f64 {
        let path = self.fixture.path;
        let at = self
            .http
            .iter()
            .position(|(_, r)| r.url.contains(path))
            .expect("a positions read is out");
        let (sent, request) = self.http.remove(at);
        self.respond(&request, status, "", body);
        self.others();
        sent
    }
    pub fn list(&mut self, rows: &str) -> f64 {
        let body = (self.fixture.list)(rows);
        self.answer(200, &body)
    }
    /// Answers `status` until `id` ends, through whatever retries the venue makes.
    pub fn refuse(&mut self, id: u32, status: u16) -> VenueError {
        for _ in 0..4 {
            if self.done(id).is_none() {
                self.answer(status, "{}");
            }
        }
        self.failure(id)
    }
    pub fn read(&mut self, command: u32) {
        self.event(Event::Command(Command::Venue {
            command,
            action: VenueAction::ReadPositions,
        }));
    }
    pub fn stream(&mut self) {
        let socket = self.socket.expect("the private socket");
        let text = self.fixture.stream;
        self.event(Event::WsMessage { socket, text });
    }
    /// Fires every timer due within `ms`.
    pub fn advance(&mut self, ms: f64) {
        let until = self.now + ms;
        while let Some(at) = self.timers.iter().position(|(_, at)| *at <= until) {
            let (timer, at) = self.timers.remove(at);
            self.now = self.now.max(at);
            self.engine.handle(self.now, Event::TimerFired { timer });
            self.collect();
        }
        self.now = self.now.max(until);
    }
    pub fn done(&self, id: u32) -> Option<Result<String, VenueError>> {
        self.notices.iter().find_map(|notice| match notice {
            Notice::CommandDone { command, result } if *command == id => Some(Ok(result.clone())),
            Notice::CommandFailed { command, error } if *command == id => Some(Err(error.clone())),
            _ => None,
        })
    }
    pub fn answered(&self, id: u32) -> String {
        match self.done(id) {
            Some(Ok(body)) => body,
            other => panic!("expected an answer for {id}: {other:?}"),
        }
    }
    pub fn failure(&self, id: u32) -> VenueError {
        match self.done(id) {
            Some(Err(error)) => {
                assert_eq!(error.outcome, Some(Outcome::NotSent));
                error
            }
            other => panic!("expected a failure for {id}: {other:?}"),
        }
    }
    pub fn open(&self) -> f64 {
        let positions = self.engine.store().positions();
        positions.iter().map(|p| p.contracts).sum()
    }
}

pub const FLAT: &str = r#"{"skipped":[],"open":[]}"#;

pub fn answers_from_a_read_asked_after_it<V: Venue>(mut d: Driver<V>) {
    d.read(40);
    assert_eq!(d.out(), 1, "one read is issued");
    assert!(d.done(40).is_none());
    let asked = d.list("");
    assert_eq!(d.answered(40), FLAT);
    d.read(39);
    let again = d.list("");
    assert_eq!(d.answered(39), FLAT);
    assert_eq!(d.open(), 0.0, "the store is flat");
    assert!(d.engine.store().positions_complete());
    // The engine may date a list by an older answer since the last proof, never by its arrival.
    let dated = d
        .engine
        .store()
        .positions_requested_at()
        .expect("a dated list");
    assert!((asked..=again).contains(&dated), "{asked} {dated} {again}");
}

pub fn names_what_is_open_and_not_what_is_closed<V: Venue>(mut d: Driver<V>) {
    let (row, zero) = (d.fixture.row, d.fixture.zero);
    d.read(41);
    d.list(row);
    let body = d.answered(41);
    assert!(
        body.contains(d.fixture.symbol) && body.contains(r#""side":"long""#),
        "{body}"
    );
    if let Some(short) = d.fixture.other_side {
        d.read(43);
        d.list(&format!("{row},{short}"));
        let body = d.answered(43);
        for side in ["long", "short"] {
            assert!(body.contains(&format!(r#""side":"{side}""#)), "{body}");
        }
    }
    d.read(42);
    d.list(zero);
    assert_eq!(d.answered(42), FLAT);
}

pub fn a_read_in_flight_never_answers_and_the_next_is_shared<V: Venue>(mut d: Driver<V>) {
    let row = d.fixture.row;
    d.read(44);
    d.read(45);
    d.read(46);
    assert_eq!(d.out(), 1, "no second read beside the first");
    d.list(row);
    assert!(d.done(44).is_some(), "its own read answers it");
    assert!(
        d.done(45).is_none() && d.done(46).is_none(),
        "the older read cannot"
    );
    assert_eq!(d.out(), 1, "one new read for both");
    d.list("");
    assert_eq!((d.answered(45), d.answered(46)), (FLAT.into(), FLAT.into()));
    assert_eq!(d.out(), 0, "and no more");
}

pub fn a_failed_or_unreadable_read_proves_nothing<V: Venue>(mut d: Driver<V>) {
    let malformed = d.fixture.malformed;
    d.read(47);
    d.list(malformed);
    d.failure(47);
    assert!(!d.engine.store().positions_complete());
    assert_eq!(d.open(), d.fixture.size, "the stored copy stands");
}

pub fn a_refused_read_fails_the_command<V: Venue>(mut d: Driver<V>) {
    d.read(48);
    d.refuse(48, 500);
    assert!(!d.engine.store().positions_complete());
    assert_eq!(d.open(), d.fixture.size, "the stored copy stands");
}

pub fn a_rate_limit_ends_every_wait_without_another_read<V: Venue>(mut d: Driver<V>) {
    d.read(49);
    d.read(50);
    assert_eq!(d.refuse(49, 429).kind, Some(ErrorKind::RateLimited));
    d.failure(50);
    assert_eq!(d.out(), 0, "no request answers a refused rate");
}

pub fn a_newer_live_update_outlives_the_read_and_is_read_again<V: Venue>(mut d: Driver<V>) {
    let streamed = d.fixture.streamed;
    d.read(51);
    d.stream();
    assert!((d.open() - streamed).abs() < 1e-9);
    d.list("");
    assert!(d.done(51).is_none(), "the update overtook that read");
    assert!((d.open() - streamed).abs() < 1e-9, "the update stands");
    d.advance(600.0);
    assert_eq!(d.out(), 1, "read again soon");
    // Newer than the update, or an exchange clock behind it would hold the old row.
    let row = d.fixture.row;
    d.list(row);
    d.answered(51);
    assert!(d.engine.store().positions_complete());
}

pub fn an_owned_row_outside_the_catalogue_is_named<V: Venue>(mut d: Driver<V>) {
    let unlisted = d.fixture.unlisted;
    d.read(52);
    d.list(unlisted);
    assert_eq!(d.answered(52), d.fixture.unlisted_answer);
}

pub fn before_the_account_loads_nothing_is_sent<V: Venue>(mut d: Driver<V>) {
    let sent = d.http.len();
    d.read(53);
    assert_ne!(d.failure(53).kind, Some(ErrorKind::Unsupported));
    assert_eq!(d.http.len(), sent);
}

macro_rules! fresh_positions_cases {
    ($engine:expr, $fixture:expr) => {
        fresh_positions_cases!(@started $engine, $fixture;
            answers_from_a_read_asked_after_it,
            names_what_is_open_and_not_what_is_closed,
            a_read_in_flight_never_answers_and_the_next_is_shared,
            a_failed_or_unreadable_read_proves_nothing,
            a_refused_read_fails_the_command,
            a_rate_limit_ends_every_wait_without_another_read,
            a_newer_live_update_outlives_the_read_and_is_read_again,
            an_owned_row_outside_the_catalogue_is_named,
        );
        #[test]
        fn before_the_account_loads_nothing_is_sent() {
            fresh_positions::before_the_account_loads_nothing_is_sent(
                fresh_positions::Driver::new($engine, $fixture),
            );
        }
    };
    (@started $engine:expr, $fixture:expr; $($case:ident,)*) => {
        $(#[test]
        fn $case() {
            fresh_positions::$case(fresh_positions::Driver::started($engine, $fixture));
        })*
    };
}

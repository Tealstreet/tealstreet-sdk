//! Native codecs and store invalidation; Engine owns auth, epochs and replay.
use super::*;
use safe_cex_engine::ControlFrame;
use safe_cex_engine::SubscriptionTopic;
use safe_cex_engine::socket_lifecycle::{
    AuthEvidence, AuthMode, AuthRecovery, Control, ControlPolicy, DataSilence, EncodedBatch, Epoch,
    FeedId, FeedPolicy, Interest, Invalidation, LifecycleEvent, RetireReason, SocketError,
    TrafficPolicy,
};

const ORDER_SUBSCRIBE_TIMEOUT_MS: f64 = 10_000.;

pub(super) struct PendingOrderTopics {
    timer: TimerId,
    topics: Vec<(&'static str, &'static str)>,
}

fn order_topics(channel: usize) -> &'static [&'static str] {
    if channel == BUSINESS {
        &["orders-algo", "algo-advance"]
    } else {
        &["orders"]
    }
}

impl Okx {
    pub(super) fn await_order_subscriptions(&mut self, cx: &mut Cx<'_, Pending>, epoch: Epoch) {
        let Some(channel) = self.feed_channel(epoch.feed()) else {
            return;
        };
        if !self.connections[channel].order_gap {
            return;
        }
        cx.hold_order_coverage();
        let topics = self
            .instrument_types()
            .iter()
            .flat_map(|kind| {
                order_topics(channel)
                    .iter()
                    .map(move |name| (*name, kind.as_str()))
            })
            .collect();
        self.connections[channel].pending_order_topics = Some(PendingOrderTopics {
            timer: cx.set_timer(ORDER_SUBSCRIBE_TIMEOUT_MS),
            topics,
        });
    }

    pub(super) fn ack_order_subscription(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        channel: usize,
        arg: &wire::Arg<'_>,
    ) {
        let connection = &mut self.connections[channel];
        let Some(topics) = &mut connection.pending_order_topics else {
            return;
        };
        topics
            .topics
            .retain(|&(name, kind)| name != arg.channel || kind != arg.inst_type);
        if !topics.topics.is_empty() {
            return;
        }
        cx.clear_timer(topics.timer);
        connection.pending_order_topics = None;
        connection.order_gap = false;
        cx.orders_stream_resumed();
        self.socket_account_ready(cx, true);
    }

    pub(super) fn order_channel_terminated(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        channel: usize,
        topic: &str,
    ) -> bool {
        if channel == PUBLIC
            || self.credentials.is_none()
            || !order_topics(channel).contains(&topic)
        {
            return false;
        }
        let Some(feed) = self.connections[channel].feed else {
            return false;
        };
        cx.notice(
            Level::Warn,
            code::SUBSCRIPTION_REJECTED,
            format!("OKX terminated the {topic} subscription at the connection limit"),
        );
        cx.retire_socket(feed, RetireReason::Closed);
        true
    }

    pub(super) fn order_subscription_timed_out(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        timer: TimerId,
    ) -> bool {
        let Some(connection) = self.connections.iter_mut().find(|connection| {
            connection
                .pending_order_topics
                .as_ref()
                .is_some_and(|pending| pending.timer == timer)
        }) else {
            return false;
        };
        connection.pending_order_topics = None;
        if let Some(feed) = connection.feed {
            cx.notice(
                Level::Warn,
                code::STREAM_UNAVAILABLE,
                "OKX order subscriptions were not confirmed",
            );
            cx.retire_socket(feed, RetireReason::Closed);
        }
        true
    }
}
#[derive(serde::Deserialize)]
struct EventName<'a> {
    #[serde(default)]
    event: Option<&'a str>,
}
#[derive(serde::Deserialize)]
struct TopicArgs<'a> {
    channel: &'a str,
    #[serde(rename = "instId", default)]
    inst_id: Option<&'a str>,
    #[serde(rename = "instType", default)]
    inst_type: Option<&'a str>,
}
/// The interest key, and wire args, of one native topic.
pub(super) fn interest_key(topic: &Topic<'_>) -> String {
    serde_json::to_string(topic).expect("native topic")
}
pub(super) fn book_topic(inst_id: &str) -> Topic<'_> {
    Topic::instrument("books", inst_id)
}
fn candle_channel(interval: Interval) -> Option<String> {
    bar(interval).map(|bar| format!("candle{bar}"))
}
pub(super) enum MissingTopic {
    /// First refusal: the topic is retired now. `reported`: another topic with
    /// the same `instId` was already warned about (an index's underlying is its own id).
    Retired { reported: bool },
    /// The topic was already retired, or its instrument has left the catalogue.
    Repeat,
}
/// The topic a 60018 message names when the frame carries no `arg`: OKX's
/// `...channel:<channel>,instId:<instId> doesn't exist. ...`, or the exact
/// `<channel> subscribe for <instId> doesn't exist`.
fn refused_topic(msg: &str) -> Option<(&str, &str)> {
    let token = |value: &str| {
        !value.is_empty() && !value.contains(|c: char| c.is_whitespace() || c == ',' || c == ':')
    };
    let (channel, id) = match msg.split_once("channel:") {
        Some((_, rest)) => {
            let (channel, rest) = rest.split_once(",instId:")?;
            (channel, rest.split_once(" doesn't exist")?.0)
        }
        None => msg
            .strip_suffix(" doesn't exist")?
            .split_once(" subscribe for ")?,
    };
    (token(channel) && token(id)).then_some((channel, id))
}
/// The instrument topic an error frame names, by its `arg` or OKX's message.
fn named_topic<'a>(message: &wire::Message<'a>) -> Option<(&'a str, &'a str)> {
    if !message.arg.inst_type.is_empty() {
        return None;
    }
    if !message.arg.channel.is_empty() && !message.arg.inst_id.is_empty() {
        Some((message.arg.channel, message.arg.inst_id))
    } else if message.arg.channel.is_empty() && message.arg.inst_id.is_empty() {
        refused_topic(message.msg)
    } else {
        None
    }
}
impl Okx {
    /// OKX's 60035 refusal to unsubscribe a public topic no longer desired: a
    /// retired topic or a departed instrument, so nothing was streaming (TEAL-588).
    pub(super) fn dropped_topic_unsubscribe_refused(
        &self,
        store: &safe_cex_engine::Store,
        message: &wire::Message<'_>,
    ) -> bool {
        if message.code != "60035" {
            return false;
        }
        let Some((channel, id)) = named_topic(message) else {
            return false;
        };
        let key = interest_key(&Topic::instrument(channel, id));
        !self
            .desired_socket_interests(store, PUBLIC)
            .iter()
            .any(|interest| interest.key.as_ref() == key)
    }
    /// A native 60018 refusal of a desired public topic retires it while the
    /// catalogue keeps its instrument. `None`: not such a refusal, reported as before.
    pub(super) fn retire_missing_public_topic(
        &mut self,
        cx: &Cx<'_, Pending>,
        message: &wire::Message<'_>,
    ) -> Option<MissingTopic> {
        if message.code != "60018" {
            return None;
        }
        let (channel, id) = named_topic(message)?;
        let key = interest_key(&Topic::instrument(channel, id));
        if self.refused_public_topics.contains_key(&key) {
            return Some(MissingTopic::Repeat);
        }
        // Bind the refusal to a real desired interest, never arbitrary wire input.
        let desired = self
            .desired_socket_interests(cx.store, PUBLIC)
            .iter()
            .any(|interest| interest.key.as_ref() == key);
        if !desired {
            // A catalogue removed it: OKX answers a subscribe sent before that.
            return self
                .departed_instruments
                .contains(id)
                .then_some(MissingTopic::Repeat);
        }
        let reported = self
            .refused_public_topics
            .values()
            .any(|refused| refused == id);
        self.refused_public_topics.insert(key, id.to_owned());
        Some(MissingTopic::Retired { reported })
    }

    /// The feed and key `desired_socket_interests` streams `topic` under.
    pub(super) fn topic_interest(
        &self,
        store: &safe_cex_engine::Store,
        topic: &SubscriptionTopic,
    ) -> Option<(FeedId, String)> {
        match topic {
            SubscriptionTopic::OrderBook { symbol } => {
                let market = store.market(symbol)?;
                let key = interest_key(&book_topic(&market.id));
                Some((self.connections[PUBLIC].feed?, key))
            }
            SubscriptionTopic::Candles { symbol, interval } => {
                let market = store.market(symbol)?;
                let channel = candle_channel(*interval)?;
                let key = interest_key(&Topic::instrument(&channel, &market.id));
                Some((self.connections[BUSINESS].feed?, key))
            }
        }
    }
    pub(super) fn feed_channel(&self, feed: FeedId) -> Option<usize> {
        self.connections.iter().position(|c| c.feed == Some(feed))
    }
    pub(super) fn desired_socket_interests(
        &self,
        store: &safe_cex_engine::Store,
        channel: usize,
    ) -> Vec<Interest> {
        let mut values = Vec::new();
        let mut add = |topic: Topic<'_>| {
            let key = interest_key(&topic);
            if channel != PUBLIC || !self.refused_public_topics.contains_key(&key) {
                values.push(Interest::from_wire_args(key));
            }
        };
        if channel == PUBLIC {
            let channels: &[&str] = if self.is_spot() {
                &["tickers"]
            } else {
                &[
                    "tickers",
                    "mark-price",
                    "index-tickers",
                    "open-interest",
                    "funding-rate",
                ]
            };
            for &name in channels {
                let mut seen = HashSet::new();
                for market in store.markets() {
                    // OKX publishes an index under the underlying, never an instrument id.
                    let id = if name == "index-tickers" {
                        match self.products.get(&market.id) {
                            Some(product) => product.underlying.as_str(),
                            None => continue,
                        }
                    } else {
                        &market.id
                    };
                    if seen.insert(id) {
                        add(Topic::instrument(name, id));
                    }
                }
            }
            for symbol in self.books.keys() {
                if let Some(m) = store.market(symbol) {
                    add(book_topic(&m.id));
                }
            }
        } else {
            if self.credentials.is_some() {
                if channel == 1 {
                    add(Topic {
                        channel: "account",
                        inst_id: None,
                        inst_type: None,
                    });
                }
                for kind in self.instrument_types() {
                    let account_topics = (channel == 1 && !self.is_spot()).then_some("positions");
                    for name in account_topics
                        .into_iter()
                        .chain(order_topics(channel).iter().copied())
                    {
                        add(Topic {
                            channel: name,
                            inst_id: None,
                            inst_type: Some(kind.as_str()),
                        });
                    }
                }
            }
            if channel == BUSINESS {
                for (symbol, interval) in self.candles.keys() {
                    if let (Some(m), Some(channel)) =
                        (store.market(symbol), candle_channel(*interval))
                    {
                        add(Topic::instrument(&channel, &m.id));
                    }
                }
            }
        }
        values
    }
    pub(super) fn managed_connect(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        channel: usize,
    ) -> Result<(), SocketError> {
        if channel != PUBLIC && self.account.startup_rejected {
            return Err(SocketError::NotPermitted);
        }
        if channel == PUBLIC && cx.public_feed_policy() != PublicFeedPolicy::Direct {
            return Ok(());
        }
        let feed = if let Some(feed) = self.connections[channel].feed {
            feed
        } else {
            let login = channel != PUBLIC && self.credentials.is_some();
            let policy = FeedPolicy {
                role: match channel {
                    PUBLIC => safe_cex_engine::SocketChannel::Public,
                    BUSINESS => safe_cex_engine::SocketChannel::Business,
                    _ => safe_cex_engine::SocketChannel::Private,
                },
                supervision: Config {
                    connect_timeout_ms: 10_000.,
                    auth_timeout_ms: login.then_some(10_000.),
                    idle_timeout_ms: 20_000.,
                    ping_interval_ms: Some(10_000.),
                    ..Config::default()
                },
                auth: if login {
                    AuthMode::Required
                } else {
                    AuthMode::None
                },
                recovery: AuthRecovery::Reconnect,
                permanent_refusal_group: (channel != PUBLIC).then_some(1),
                traffic: TrafficPolicy::PongOnly,
                controls: ControlPolicy::Native,
                invalidation: if channel == PUBLIC {
                    Invalidation::Required
                } else {
                    Invalidation::None
                },
                // OKX EEA (772 markets, about 40 subscribe frames) resets a
                // public socket that writes them all in the open tick; 50 ms
                // between frames streams at line rate. Global takes the burst.
                subscription_interval_ms: if channel == PUBLIC && self.options.eea {
                    50.
                } else {
                    0.
                },
                close_floors: &[],
                // Tickers and books stream all session; a socket with only those gone quiet is dead.
                data_silence: (channel == PUBLIC).then_some(DataSilence {
                    after_ms: DataSilence::AFTER_MS,
                    streams: &[r#"{"channel":"tickers""#, r#"{"channel":"books""#],
                }),
            };
            let feed = cx.register_socket_feed(policy)?;
            self.connections[channel].feed = Some(feed);
            feed
        };
        cx.connect_socket(
            feed,
            safe_cex_engine::SocketSpec::new(self.socket_url(channel)),
        )?;
        Ok(())
    }
    pub(super) fn managed_control(&self, feed: FeedId, authenticated: bool, text: &str) -> Control {
        if text == "pong" {
            return Control::Pong;
        }
        let Some(channel) = self.feed_channel(feed) else {
            return Control::Other;
        };
        if channel == PUBLIC || !text.trim_start().starts_with('{') {
            return Control::Other;
        }
        let Ok(message) = serde_json::from_str::<wire::Message<'_>>(text) else {
            // Recognize a claimed login with a malformed code without treating
            // unrelated malformed traffic as authentication evidence.
            return match serde_json::from_str::<EventName<'_>>(text) {
                Ok(value) if value.event == Some("login") => Control::Auth(AuthEvidence::Malformed),
                _ => Control::Other,
            };
        };
        if message.event == "login" {
            if message.code.is_empty() {
                Control::Auth(AuthEvidence::Malformed)
            } else if message.code == "0" {
                Control::Auth(AuthEvidence::Accepted)
            } else {
                Control::Auth(AuthEvidence::Rejected(account::socket_login_error(
                    message.code,
                    message.msg,
                )))
            }
        } else if message.event == "error" && !authenticated {
            Control::Auth(AuthEvidence::Rejected(account::socket_login_error(
                message.code,
                message.msg,
            )))
        } else {
            Control::Other
        }
    }
    pub(super) fn managed_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: LifecycleEvent,
    ) -> Result<(), SocketError> {
        match event {
            LifecycleEvent::Opened(epoch) => {
                let channel = self.feed_channel(epoch.feed()).ok_or(SocketError::Stale)?;
                if channel != PUBLIC && self.credentials.is_some() {
                    self.login(cx, channel);
                }
                if channel != PUBLIC && self.credentials.is_some() {
                    cx.send(epoch.socket(), ControlFrame::heartbeat("ping"));
                }
            }
            LifecycleEvent::Ready { epoch, reopened } => {
                let channel = self.feed_channel(epoch.feed()).ok_or(SocketError::Stale)?;
                if channel != PUBLIC && self.credentials.is_some() {
                    let desired = self.desired_socket_interests(cx.store, channel);
                    let required: Vec<_> = desired
                        .iter()
                        .filter(|interest| {
                            serde_json::from_str::<TopicArgs<'_>>(&interest.wire_args)
                                .is_ok_and(|args| !args.channel.starts_with("candle"))
                        })
                        .map(|interest| interest.key.to_string())
                        .collect();
                    let keys: Vec<_> = required.iter().map(String::as_str).collect();
                    cx.set_socket_interests_then(
                        epoch.feed(),
                        desired,
                        &keys,
                        Pending::SocketRefresh { reopened },
                    )?;
                } else {
                    self.propose_interests(cx, channel)?;
                }
                if channel == PUBLIC || self.credentials.is_none() {
                    cx.send_after_socket_interests(epoch.feed(), "ping".into())?;
                }
            }
            LifecycleEvent::AuthFailure {
                evidence, terminal, ..
            } => {
                let error = match evidence {
                    AuthEvidence::Rejected(e) => e,
                    _ => safe_cex_engine::VenueError::new("Malformed OKX login response"),
                };
                if terminal {
                    self.reject_startup(cx, error, true);
                } else {
                    cx.notice(Level::Error, code::STREAM_UNAVAILABLE, error.message);
                }
            }
            LifecycleEvent::Retired { epoch, .. } => {
                let channel = self.feed_channel(epoch.feed()).ok_or(SocketError::Stale)?;
                if let Some(pending) = self.connections[channel].pending_order_topics.take() {
                    cx.clear_timer(pending.timer);
                }
                if channel == crate::account::PRIVATE {
                    self.positions_stream_lost(cx);
                }
                if channel == PUBLIC {
                    for (symbol, state) in &mut self.books {
                        let published = state.sequence.is_some() || !state.book.is_empty();
                        state.sequence = None;
                        state.recovering = false;
                        state.book.clear();
                        if published {
                            cx.book_changed(symbol);
                        }
                    }
                } else if self.credentials.is_some() {
                    self.connections[channel].order_gap = true;
                    cx.hold_order_coverage();
                }
            }
            LifecycleEvent::Ping(epoch) => cx.send(epoch.socket(), ControlFrame::heartbeat("ping")),
            LifecycleEvent::Reconnect(feed) => {
                let channel = self.feed_channel(feed).ok_or(SocketError::Stale)?;
                self.managed_connect(cx, channel)?;
            }
            LifecycleEvent::InterestsRefused { error, .. } => return Err(error),
            _ => {}
        }
        Ok(())
    }
    pub(super) fn managed_encode(
        &self,
        store: &safe_cex_engine::Store,
        feed: FeedId,
        subscribe: bool,
        items: &[Interest],
        emit: &mut dyn FnMut(EncodedBatch) -> Result<(), SocketError>,
    ) -> Result<(), SocketError> {
        let channel = self.feed_channel(feed).ok_or(SocketError::Stale)?;
        // The native order is the first market matching either the instrument
        // or its underlying. Resolve it once, not inside each sort comparison.
        let mut ordinals = HashMap::new();
        for (index, market) in store.markets().iter().enumerate() {
            ordinals.entry(market.id.as_str()).or_insert(index);
            if let Some(product) = self.products.get(&market.id) {
                ordinals.entry(product.underlying.as_str()).or_insert(index);
            }
        }
        let rank = |v: &TopicArgs<'_>| {
            let name = v.channel;
            let kind = usize::from(v.inst_type == Some("FUTURES"));
            let order = if channel == PUBLIC {
                // Books lead: the feed is paced, so a watched book must not
                // wait behind OKX EEA's 40-frame ticker sweep.
                match name {
                    "books" => 0,
                    "tickers" => 1,
                    "mark-price" => 2,
                    "index-tickers" => 3,
                    "open-interest" => 4,
                    "funding-rate" => 5,
                    _ => 100,
                }
            } else {
                match name {
                    "account" => 0,
                    "positions" | "orders-algo" => 1 + kind * 2,
                    "orders" | "algo-advance" => 2 + kind * 2,
                    _ => 100,
                }
            };
            let id = v.inst_id.unwrap_or("");
            let index = ordinals.get(id).copied().unwrap_or(usize::MAX);
            (order, index)
        };
        let mut values = items
            .iter()
            .map(|item| {
                serde_json::from_str::<TopicArgs<'_>>(&item.wire_args)
                    .map(|value| (item, rank(&value)))
                    .map_err(|_| SocketError::InvalidInterest)
            })
            .collect::<Result<Vec<_>, _>>()?;
        values.sort_by_key(|(_, rank)| *rank);
        let mut batch = Vec::new();
        let flush = |batch: &mut Vec<&Interest>,
                     emit: &mut dyn FnMut(EncodedBatch) -> Result<(), SocketError>|
         -> Result<(), SocketError> {
            if batch.is_empty() {
                return Ok(());
            }
            let args = batch
                .iter()
                .map(|i| i.wire_args.as_ref())
                .collect::<Vec<_>>()
                .join(",");
            emit(EncodedBatch {
                text: format!(
                    r#"{{"op":"{}","args":[{}]}}"#,
                    if subscribe {
                        "subscribe"
                    } else {
                        "unsubscribe"
                    },
                    args
                ),
                covered_keys: batch.iter().map(|i| i.key.clone()).collect(),
            })?;
            batch.clear();
            Ok(())
        };
        for (item, rank) in values {
            if rank.0 == 100 {
                flush(&mut batch, emit)?;
                batch.push(item);
                flush(&mut batch, emit)?;
            } else {
                batch.push(item);
                if batch.len() == 100 {
                    flush(&mut batch, emit)?;
                }
            }
        }
        flush(&mut batch, emit)
    }
}

#[cfg(test)]
mod encoding_tests {
    use super::*;
    use safe_cex_engine::test_support::ProbeVenue;

    fn market(id: String, index: usize) -> Market {
        Market {
            id,
            symbol: format!("S{index}"),
            pretty_symbol: None,
            base: "B".into(),
            quote: "USDT".into(),
            active: true,
            precision: Precision {
                amount: 1.,
                price: 0.1,
            },
            limits: Limits {
                amount: MinMax { min: 1., max: 100. },
                leverage: MinMax { min: 1., max: 10. },
                price: None,
            },
            contract_size: Some(1.),
            is_expiring: None,
            is_inverse: None,
            is_spot: None,
            is_perpetual: Some(true),
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }
    }

    /// TEAL-588: OKX publishes an index under the product's underlying, never under
    /// an instrument id, so a market without product metadata streams no index.
    #[test]
    fn index_tickers_follow_product_underlyings_only() {
        let probe = ProbeVenue::new(
            Okx::new(Options::default()),
            |venue: &mut Okx, cx: &mut Cx<'_, Pending>| {
                venue.products.insert(
                    "ZEC-USDT-SWAP".into(),
                    Product {
                        kind: InstrumentType::Swap,
                        underlying: "ZEC-USDT".into(),
                        settle_ccy: "USDT".into(),
                    },
                );
                cx.store.set_markets(vec![
                    market("ZEC-USDT-SWAP".into(), 0),
                    market("RVN-USDT-SWAP".into(), 1),
                ]);
                venue.managed_connect(cx, PUBLIC).unwrap();
            },
        );
        let mut engine = safe_cex_engine::test_support::seeded_engine(probe);
        engine.start(0.);
        let venue = &engine.venue().venue;
        let index: Vec<_> = venue
            .desired_socket_interests(engine.store(), PUBLIC)
            .iter()
            .filter_map(|interest| {
                let args = serde_json::from_str::<TopicArgs<'_>>(&interest.wire_args).unwrap();
                (args.channel == "index-tickers").then(|| args.inst_id.unwrap().to_owned())
            })
            .collect();
        assert_eq!(index, ["ZEC-USDT"]);
    }

    #[test]
    fn large_catalog_encoding_preserves_topic_market_and_first_underlying_order() {
        let probe = ProbeVenue::new(
            Okx::new(Options::default()),
            |venue: &mut Okx, cx: &mut Cx<'_, Pending>| {
                let mut markets = Vec::new();
                for index in 0..128 {
                    let id = format!("M{index}");
                    venue.products.insert(
                        id.clone(),
                        Product {
                            kind: InstrumentType::Swap,
                            underlying: format!("U{}", index / 2),
                            settle_ccy: "USDT".into(),
                        },
                    );
                    markets.push(market(id, index));
                }
                cx.store.set_markets(markets);
                venue.managed_connect(cx, PUBLIC).unwrap();
            },
        );
        let mut engine = safe_cex_engine::test_support::seeded_engine(probe);
        engine.start(0.);
        let venue = &engine.venue().venue;
        let mut interests = venue.desired_socket_interests(engine.store(), PUBLIC);
        interests.reverse();
        interests.push(Interest {
            key: "book".into(),
            wire_args: r#"{"channel":"books","instId":"M0"}"#.into(),
        });
        let mut batches = Vec::new();
        venue
            .managed_encode(
                engine.store(),
                venue.connections[PUBLIC].feed.unwrap(),
                true,
                &interests,
                &mut |batch| {
                    batches.push(batch);
                    Ok(())
                },
            )
            .unwrap();
        let mut actual = Vec::new();
        for batch in &batches {
            let args = batch
                .text
                .strip_prefix(r#"{"op":"subscribe","args":["#)
                .unwrap()
                .strip_suffix("]}")
                .unwrap();
            actual.extend(
                serde_json::from_str::<Vec<TopicArgs<'_>>>(&format!("[{args}]"))
                    .unwrap()
                    .into_iter()
                    .map(|arg| (arg.channel.to_owned(), arg.inst_id.unwrap().to_owned())),
            );
        }
        // A watched book leads the paced stream.
        let mut expected = vec![("books".to_owned(), "M0".to_owned())];
        for topic in [
            "tickers",
            "mark-price",
            "index-tickers",
            "open-interest",
            "funding-rate",
        ] {
            for index in 0..if topic == "index-tickers" { 64 } else { 128 } {
                expected.push((
                    topic.into(),
                    if topic == "index-tickers" {
                        format!("U{index}")
                    } else {
                        format!("M{index}")
                    },
                ));
            }
        }
        assert_eq!(actual, expected);
        assert_eq!(
            batches
                .iter()
                .map(|batch| batch.covered_keys.len())
                .collect::<Vec<_>>(),
            [100, 100, 100, 100, 100, 77]
        );
    }
}

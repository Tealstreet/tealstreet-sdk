//! Bitrue's three engine-managed connections: market data, the listen-key account stream, and
//! history on demand (`reads.rs`). The engine owns their deadlines, silence checks and backoff.
use crate::{Bitrue, Pending};
use safe_cex_engine::socket::Config;
use safe_cex_engine::socket_lifecycle::{
    AuthMode, AuthRecovery, ControlPolicy, FeedId, FeedPolicy, Invalidation, LifecycleEvent,
    SocketError, TrafficPolicy,
};
use safe_cex_engine::{Cx, SocketChannel, Venue};

#[derive(Clone, Copy)]
pub(crate) struct Feeds {
    pub(crate) public: FeedId,
    pub(crate) private: FeedId,
    pub(crate) history: FeedId,
}
fn policy(role: SocketChannel, supervision: Config) -> FeedPolicy {
    FeedPolicy {
        role,
        supervision,
        // The listen key in the URL is the private credential; no connection logs in.
        auth: AuthMode::None,
        recovery: AuthRecovery::Reconnect,
        permanent_refusal_group: None,
        traffic: TrafficPolicy::AnyText,
        controls: ControlPolicy::None,
        invalidation: Invalidation::Required,
        subscription_interval_ms: 0.0,
        close_floors: &[],
        data_silence: None,
    }
}
impl Bitrue {
    pub(crate) fn register_feeds(&mut self, cx: &mut Cx<'_, Pending>) -> Result<(), SocketError> {
        if self.feeds.is_some() {
            return Ok(());
        }
        let streaming = Config {
            idle_timeout_ms: 20_000.0,
            ..Config::default()
        };
        // A chart waits for this one, so it gives up on a dial sooner and tries again sooner.
        let on_demand = Config {
            connect_timeout_ms: 5_000.0,
            backoff_cap_ms: 10_000.0,
            ..Config::default()
        };
        self.feeds = Some(Feeds {
            public: cx.register_socket_feed(policy(SocketChannel::Public, streaming))?,
            private: cx.register_socket_feed(policy(SocketChannel::Private, streaming))?,
            // Not the public role: hosts keep that one closed on engines without a feed of their own.
            history: cx.register_socket_feed(policy(SocketChannel::Business, on_demand))?,
        });
        Ok(())
    }
    pub(crate) fn socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: LifecycleEvent,
    ) -> Result<(), SocketError> {
        match event {
            LifecycleEvent::Opened(epoch) => self.on_open(cx, epoch.socket()),
            LifecycleEvent::Retired { epoch, .. } => self.on_close(cx, epoch.socket(), 1006),
            LifecycleEvent::Reconnect(feed) => match self.feeds {
                Some(feeds) if feed == feeds.public => self.open_public(cx),
                Some(feeds) if feed == feeds.private => self.acquire_listen_key(cx),
                Some(feeds) if feed == feeds.history => self.dial_reads(cx),
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }
}

//! LOCAL host native frame sections, including host-observed socket state.
use safe_cex_engine::{Action, SocketChannel, SocketId};
use safe_cex_store_frames::{Emitter, Inputs};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

#[derive(Default)]
struct Stats {
    open: u32,
    initialized: u32,
    last: f64,
    close: Option<u16>,
    closed_at: f64,
    closes: u32,
    streak: u32,
    #[cfg(feature = "okx")]
    disconnects: u32,
}
struct Socket {
    groups: Vec<usize>,
    open: bool,
    initialized: bool,
}
#[derive(Default)]
pub(crate) struct LocalFrames {
    pub(crate) inputs: Rc<RefCell<Inputs>>,
    emitter: Emitter,
    sockets: HashMap<SocketId, Socket>,
    stats: [Stats; 3],
    now: f64,
}
impl LocalFrames {
    pub(crate) fn new(venue: &str, realtime_last_price: bool) -> Self {
        let this = Self::default();
        *this.inputs.borrow_mut() = Inputs::new("", venue, realtime_last_price);
        this
    }
    pub(crate) fn actions(&mut self, actions: &[Action]) {
        for action in actions {
            match action {
                Action::WsConnect {
                    socket,
                    channel,
                    public_topics,
                    ..
                } => {
                    self.closed(*socket, None, self.now);
                    let role = match channel {
                        Some(SocketChannel::Private) => 2,
                        Some(SocketChannel::Business) => 1,
                        _ => 0,
                    };
                    let mut groups = vec![role];
                    if *public_topics && role != 0 {
                        groups.push(0);
                    }
                    self.sockets.insert(
                        *socket,
                        Socket {
                            groups,
                            open: false,
                            initialized: false,
                        },
                    );
                }
                Action::WsClose { socket } => self.closed(*socket, None, self.now),
                _ => {}
            }
        }
    }
    pub(crate) fn opened(&mut self, id: SocketId, now: f64) {
        self.now = now;
        if let Some(s) = self.sockets.get_mut(&id)
            && !s.open
        {
            s.open = true;
            for &g in &s.groups {
                self.stats[g].open += 1;
            }
        }
    }
    pub(crate) fn received(&mut self, id: SocketId, now: f64) {
        self.now = now;
        if let Some(s) = self.sockets.get_mut(&id) {
            for &g in &s.groups {
                let stat = &mut self.stats[g];
                stat.last = now;
                if s.open && !s.initialized {
                    stat.initialized += 1;
                    stat.streak = 0;
                }
            }
            s.initialized |= s.open;
        }
    }
    pub(crate) fn closed(&mut self, id: SocketId, code: Option<u16>, now: f64) {
        self.now = now;
        if let Some(s) = self.sockets.remove(&id) {
            for g in s.groups {
                let stat = &mut self.stats[g];
                stat.open -= u32::from(s.open);
                stat.initialized -= u32::from(s.initialized);
                #[cfg(feature = "okx")]
                if g == 1 {
                    stat.disconnects = stat.disconnects.saturating_add(u32::from(s.open));
                }
                if let Some(code) = code {
                    stat.close = Some(code);
                    stat.closed_at = now;
                    stat.closes += 1;
                    stat.streak += 1;
                }
            }
        }
    }
    pub(crate) fn frame(
        &mut self,
        frame: Vec<u8>,
        store: Option<&safe_cex_engine::Store>,
        snapshot: bool,
        now: f64,
    ) -> Vec<u8> {
        let Some(store) = store else {
            return frame;
        };
        self.now = now;
        let summary = |groups: &[usize]| {
            let initialized: Vec<_> = groups
                .iter()
                .map(|&g| &self.stats[g])
                .filter(|s| s.initialized > 0)
                .collect();
            let healthy = initialized.is_empty()
                || initialized
                    .iter()
                    .any(|s| s.open > 0 && s.last > 0.0 && now - s.last < 60_000.0);
            let last = initialized
                .iter()
                .map(|s| s.last)
                .reduce(f64::max)
                .filter(|t| *t > 0.0);
            let latest = groups
                .iter()
                .map(|&g| &self.stats[g])
                .filter(|s| s.close.is_some())
                .max_by(|a, b| a.closed_at.total_cmp(&b.closed_at));
            (
                healthy,
                !initialized.is_empty(),
                last,
                latest.and_then(|s| s.close),
                groups.iter().map(|&g| self.stats[g].closes).sum::<u32>(),
                groups.iter().map(|&g| self.stats[g].streak).sum::<u32>(),
            )
        };
        let public = summary(&[0, 1]);
        let private = summary(&[2]);
        let health = serde_json::json!({
            "publicHealthy":public.0,"privateHealthy":private.0,"publicInitialized":public.1,"privateInitialized":private.1,
            "publicLastMessage":public.2,"privateLastMessage":private.2,"publicCloseCode":public.3,"privateCloseCode":private.3,
            "publicCloseCountTotal":public.4,"privateCloseCountTotal":private.4,"publicCloseStreak":public.5,"privateCloseStreak":private.5,
            "publicReconnectPaused":false,"privateReconnectPaused":false,
        });
        #[cfg(feature = "okx")]
        let health = {
            let mut health = health;
            let business = &self.stats[1];
            health["businessInitialized"] = (business.initialized > 0).into();
            health["businessDisconnectCount"] = business.disconnects.into();
            health
        };
        let mut input = self.inputs.borrow_mut();
        input.socket_health(&health);
        self.emitter.frame(frame, store, &input, snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "okx")]
    #[test]
    fn okx_business_disconnect_is_visible_when_private_stays_initialized() {
        let mut host = LocalFrames::new("okx", false);
        let store = safe_cex_engine::Store::default();
        let health = |host: &mut LocalFrames, now| {
            let frame = host.frame(safe_cex_store_frames::empty(now), Some(&store), true, now);
            let (_, data) = safe_cex_engine::wire::sections(&frame)
                .find(|(kind, _)| *kind == 26)
                .unwrap();
            safe_cex_store_frames::decode_section(data).unwrap()
        };
        let connect = |host: &mut LocalFrames, id, channel, now| {
            host.actions(&[Action::WsConnect {
                socket: id,
                url: "wss://fixture.invalid".into(),
                binary: false,
                headers: vec![],
                channel: Some(channel),
                public_topics: false,
                context: None,
            }]);
            host.opened(id, now);
            host.received(id, now);
        };
        let private = SocketId(1);
        let business = SocketId(2);
        connect(&mut host, private, SocketChannel::Private, 1_000.0);
        connect(&mut host, business, SocketChannel::Business, 1_000.0);
        let up = health(&mut host, 1_000.0);
        assert_eq!(up["privateInitialized"], true);
        assert_eq!(up["businessInitialized"], true);
        assert_eq!(up["businessDisconnectCount"].as_f64(), Some(0.0));

        host.closed(business, None, 2_000.0);
        host.received(private, 62_000.0);
        let down = health(&mut host, 62_000.0);
        assert_eq!(down["privateInitialized"], true);
        assert_eq!(down["businessInitialized"], false);
        assert_eq!(down["businessDisconnectCount"].as_f64(), Some(1.0));

        connect(&mut host, SocketId(3), SocketChannel::Business, 62_100.0);
        let back = health(&mut host, 62_100.0);
        assert_eq!(back["privateInitialized"], true);
        assert_eq!(back["businessInitialized"], true);
        assert_eq!(back["businessDisconnectCount"].as_f64(), Some(1.0));
    }

    #[test]
    fn local_socket_lifecycle_and_shared_public_role_are_native_sections() {
        let mut host = LocalFrames::new("bybit", false);
        host.actions(&[Action::WsConnect {
            socket: SocketId(1),
            url: "wss://fixture.invalid".into(),
            binary: false,
            headers: vec![],
            channel: Some(SocketChannel::Private),
            public_topics: true,
            context: None,
        }]);
        let store = safe_cex_engine::Store::default();
        let health = |host: &mut LocalFrames, now| {
            let bytes = host.frame(safe_cex_store_frames::empty(now), Some(&store), true, now);
            let (_, data) = safe_cex_engine::wire::sections(&bytes)
                .find(|(kind, _)| *kind == 26)
                .unwrap();
            safe_cex_store_frames::decode_section(data).unwrap()
        };
        host.opened(SocketId(1), 1000.0);
        host.received(SocketId(1), 1001.0);
        let up = health(&mut host, 1001.0);
        assert_eq!(up.get("privateInitialized").unwrap().as_bool(), Some(true));
        assert_eq!(up.get("publicInitialized").unwrap().as_bool(), Some(true));
        assert_eq!(up.get("privateHealthy").unwrap().as_bool(), Some(true));
        let stale = health(&mut host, 61_001.0);
        assert_eq!(stale.get("privateHealthy").unwrap().as_bool(), Some(false));
        host.closed(SocketId(1), Some(1006), 61_002.0);
        let closed = health(&mut host, 61_002.0);
        assert_eq!(
            closed.get("privateInitialized").unwrap().as_bool(),
            Some(false)
        );
        assert_eq!(
            closed.get("publicInitialized").unwrap().as_bool(),
            Some(false)
        );
        assert_eq!(
            closed.get("privateCloseCode").unwrap().as_f64(),
            Some(1006.0)
        );
        assert_eq!(
            closed.get("publicCloseCountTotal").unwrap().as_f64(),
            Some(1.0)
        );
    }
}

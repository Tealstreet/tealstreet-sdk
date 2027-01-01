//! One HOW socket's sign-in after it opened. The tunnel asks for a newer token shortly
//! before the accepted one ends, and from then on refuses requests without forwarding them.
use crate::routing::ProxyTokenProvider;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::time::Instant;

/// How often a socket asked to renew looks for a newer token.
pub(crate) const RENEWAL_POLL: Duration = Duration::from_millis(250);
/// The tunnel answers a sign-in at once; after this long it is sent again.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// The tunnel closes a socket 10 s after its token ended. One still open and signed out
/// after this long is replaced from here.
const SIGNED_OUT_LIMIT: Duration = Duration::from_secs(15);

type NextToken = Pin<Box<dyn Future<Output = String> + Send>>;

pub(crate) struct SignIn {
    tokens: ProxyTokenProvider,
    /// The token last accepted; none when the tunnel admitted the socket by its address.
    accepted: Option<String>,
    /// The newer token last refused, so it is tried once.
    refused: Option<String>,
    /// The token to send next, once there is one.
    next: Option<NextToken>,
    /// A sign-in is out, or about to be: the tunnel's answer decides what may be sent.
    settling: bool,
    sent: Option<(String, Instant)>,
    signed_out: Option<Instant>,
    /// Counts accepted sign-ins, so a late refusal is known to be the previous one's.
    pub(crate) epoch: u64,
}

impl SignIn {
    pub(crate) fn new(tokens: ProxyTokenProvider, accepted: Option<String>) -> Self {
        Self {
            tokens,
            accepted,
            refused: None,
            next: None,
            settling: false,
            sent: None,
            signed_out: None,
            epoch: 0,
        }
    }

    pub(crate) fn signed_in(&self) -> bool {
        self.signed_out.is_none()
    }

    pub(crate) fn settling(&self) -> bool {
        self.settling
    }

    pub(crate) fn overdue(&self) -> bool {
        self.signed_out
            .is_some_and(|since| since.elapsed() >= SIGNED_OUT_LIMIT)
    }

    fn sign_out(&mut self) {
        self.signed_out.get_or_insert_with(Instant::now);
    }

    /// Looks for a token the tunnel has neither accepted nor refused yet.
    fn look_for_newer(&mut self) {
        if self.settling || self.next.is_some() {
            return;
        }
        let tokens = self.tokens.clone();
        let known = [self.accepted.clone(), self.refused.clone()];
        self.next = Some(Box::pin(async move {
            loop {
                if let Ok(token) = tokens().await
                    && !token.is_empty()
                    && !known.iter().flatten().any(|known| *known == token)
                {
                    return token;
                }
                tokio::time::sleep(RENEWAL_POLL).await;
            }
        }));
    }

    /// The token to send now; pending while there is none. Safe to drop and call again.
    pub(crate) async fn next_token(&mut self) -> String {
        if let Some((_, answer_by)) = &self.sent {
            tokio::time::sleep_until(*answer_by).await;
            self.sent = None;
            self.settling = false;
            self.sign_out();
            self.look_for_newer();
        }
        let Some(next) = &mut self.next else {
            return std::future::pending().await;
        };
        let token = next.await;
        self.next = None;
        token
    }

    pub(crate) fn sent(&mut self, token: String) {
        self.settling = true;
        self.sent = Some((token, Instant::now() + ANSWER_TIMEOUT));
    }

    /// An `rpc.auth` from the tunnel: the answer to a sign-in, or its request for one.
    pub(crate) fn answered(&mut self, accepted: bool) {
        let sent = self.sent.take().map(|(token, _)| token);
        if accepted {
            self.signed_out = None;
            self.epoch += 1;
            if let Some(token) = sent {
                self.settling = false;
                let restored = self.accepted.as_ref() == Some(&token);
                self.accepted = Some(token);
                if restored {
                    self.look_for_newer();
                }
            }
            return;
        }
        let Some(token) = sent else {
            self.look_for_newer();
            return;
        };
        // A refusal ends the session, so the token it was to replace signs in again.
        self.sign_out();
        match &self.accepted {
            Some(previous) if *previous != token => {
                self.next = Some(Box::pin(std::future::ready(previous.clone())));
                self.refused = Some(token);
            }
            _ => {
                self.settling = false;
                if self.accepted.is_none() {
                    self.refused = Some(token);
                }
                self.look_for_newer();
            }
        }
    }

    /// The tunnel refused a request sent under sign-in `epoch`, because that had ended.
    pub(crate) fn request_refused(&mut self, epoch: u64) {
        if epoch == self.epoch {
            self.sign_out();
            self.look_for_newer();
        }
    }
}

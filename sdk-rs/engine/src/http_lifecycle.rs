//! Managed HTTP preparation and the engine's synchronous final claim.
use super::*;
#[cfg(feature = "session-bearer")]
use crate::request_context::SessionBearer;
use crate::request_context::{
    Attempt, Claim, Context, Error, HttpAction, HttpRelease, Lifecycle, Operation, Owner, Permit,
    Preparation, Prepared, ReleaseTime, ResponseProof, RoutingIntent, Session, SessionHeaders,
    SessionPlacement,
};

#[path = "websocket_write.rs"]
mod websocket_write;
pub use websocket_write::{
    WebSocketCommit, WebSocketHandoff, WebSocketWrite, WebSocketWriteBinding,
};

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "http_read_budget_tests.rs"]
mod read_budget_tests;

#[cfg(test)]
#[path = "http_unsigned_headers_tests.rs"]
mod unsigned_headers_tests;

#[cfg(feature = "http-mutation-barriers")]
#[path = "http_group.rs"]
mod mutation_group;

enum SigningReadiness {
    Waiting,
    Reprepare,
    Ready {
        attempt: RequestId,
        was_waiting: bool,
        bearer: Option<Bearer>,
    },
}

// Holds the recipe through a failure callback, matching the original local's lifetime.
struct HttpSigningCompletion {
    pending: Option<crate::signing_dispatch::Pending>,
    outbound: Option<Action>,
    error: Option<crate::signing::SignError>,
    preparation: Option<Preparation>,
    stale: bool,
    #[cfg(feature = "dispatch-nonce")]
    nonce_stale: bool,
}

impl HttpSigningCompletion {
    #[inline(never)]
    fn new(completion: crate::signing_dispatch::Completion) -> Self {
        use crate::signing_dispatch::Completion;
        #[cfg(feature = "dispatch-nonce")]
        let nonce_stale = matches!(&completion, Completion::NonceStale(_));
        let (pending, outbound, error, stale) = match completion {
            Completion::Ready(pending, outbound) => (pending, Some(outbound), None, false),
            Completion::Stale(pending) | Completion::NonceStale(pending) => {
                (pending, None, None, true)
            }
            Completion::Failed(pending, error) => (pending, None, Some(error), false),
        };
        Self {
            pending: Some(pending),
            outbound,
            error,
            preparation: None,
            stale,
            #[cfg(feature = "dispatch-nonce")]
            nonce_stale,
        }
    }
}

struct SignedHttp {
    token: Preparation,
    permit: Permit,
    packet: HttpRequest,
    pending: crate::signing_dispatch::Pending,
}

enum ManagedRecipe {
    Unsigned(&'static [(&'static str, &'static str)]),
    Signed(Box<dyn crate::SignStep>),
    #[cfg(feature = "dispatch-nonce")]
    SelectedRead(
        Box<dyn crate::SignStep>,
        Option<std::sync::Arc<crate::nonce::ClaimAuthority>>,
    ),
    /// A signed recipe with the explicit Selection that chose its credential.
    #[cfg(feature = "sign-meta")]
    Selected(
        Box<dyn crate::SignStep>,
        crate::credential_selection::Selection,
    ),
}

/// The one role source for a managed signing task, checked against its
/// Context before any ID: a nonce claim's own Selection, or an explicit one.
#[cfg(feature = "sign-meta")]
fn sign_role(
    claim: Option<&crate::nonce::ClaimAuthority>,
    explicit: Option<crate::credential_selection::Selection>,
    context: &Context,
) -> Result<Option<crate::credential_selection::CredentialRole>, Error> {
    use crate::credential_selection::CredentialRole;
    let selection = match (claim, explicit) {
        (Some(_), Some(_)) => return Err(Error::Invalid),
        #[cfg(feature = "dispatch-nonce")]
        (Some(claim), None) => claim.selection,
        // Without dispatch-nonce a claimed recipe was already refused.
        #[cfg(not(feature = "dispatch-nonce"))]
        (Some(_), None) => return Err(Error::Invalid),
        (None, Some(selection)) => selection,
        (None, None) => return Ok(None),
    };
    let role = selection.role();
    let session = matches!(context.owner(), Owner::Session { .. });
    let fits = match role {
        CredentialRole::SessionAuth => session,
        _ if session => false,
        CredentialRole::Mutation => context.operation() == Operation::Mutation,
        CredentialRole::Read { .. } | CredentialRole::PrimaryRead { .. } => {
            context.operation() == Operation::Read
        }
    };
    if !fits || context.credential().map(|c| c.slot) != Some(selection.slot()) {
        return Err(Error::Invalid);
    }
    Ok(Some(role))
}

#[cfg(feature = "dispatch-nonce")]
enum ClaimAdmission<'a> {
    Mutable(&'a mut dyn FnMut(&HttpRelease) -> Result<crate::request_context::Admission, Error>),
    NonceUnscheduled(&'a mut dyn FnMut(&HttpRelease) -> Result<(), Error>),
}

#[cfg(feature = "dispatch-nonce")]
struct ClaimObservation<'a> {
    signing_release: &'a mut Option<crate::SigningRelease>,
    nonce_stale: &'a mut bool,
}

pub(super) struct Managed {
    pub(super) websocket: Option<SocketId>,
    lifecycle: Lifecycle,
    original: HttpRequest,
    pub(super) timer: TimerId,
    response_started: bool,
    signing_attempt: Option<RequestId>,
    recipe: Option<crate::signing_dispatch::Pending>,
    /// Decided at issue from the binding; reprepare never re-derives it.
    intent: RoutingIntent,
    bearer: Option<Bearer>,
    #[cfg(feature = "http-mutation-barriers")]
    group: Option<Box<mutation_group::Member>>,
    waiting_route: Option<Prepared>,
    /// The signing role captured at admission; see `Engine::sign_meta`.
    #[cfg(feature = "sign-meta")]
    role: Option<crate::credential_selection::CredentialRole>,
    /// Host authority guards held from signing activation until the signature completes
    /// (TEAL-872), so no revocation lands while the provider signs.
    #[cfg(not(target_arch = "wasm32"))]
    signing_authority: Option<request_context_registry::SendGuards>,
}

/// A Session-bound packet's generation and the revision its header carries.
/// The engine keeps no token: only the Bind packet holds a copy. `floor` is the
/// highest revision this call must not bind again: raised only when the claim
/// fence finds the bundle moved or cleared (or by an owner's seed), so an
/// ordinary Stale reprepare re-binds at the unchanged revision.
#[cfg(feature = "session-bearer")]
#[derive(Clone, Copy)]
struct Bearer {
    generation: u64,
    revision: Option<u64>,
    floor: Option<u64>,
}

#[cfg(feature = "session-bearer")]
impl Bearer {
    fn new(generation: u64) -> Option<Self> {
        Some(Self {
            generation,
            revision: None,
            floor: None,
        })
    }
    fn generation(&self) -> u64 {
        self.generation
    }
    fn bound_revision(&self) -> Option<u64> {
        self.revision
    }
    /// The claim fence found the bound bundle moved or cleared: never bind
    /// its revision again.
    fn fence(&mut self) {
        self.floor = self.floor.max(self.revision);
    }
    fn forget_revision(&mut self) {
        self.revision = None;
    }
    /// Claim-time fence: no token copy, clone or allocation.
    fn current<V: Venue>(
        &self,
        venue: &V,
        registry: &request_context_registry::ContextRegistry,
    ) -> Result<Option<u64>, Error> {
        if !registry.session_generation_live(self.generation) {
            return Err(Error::Revoked);
        }
        Ok(venue.session_bearer_revision(self.generation))
    }

    /// The Bind-site read: the one copy of the token, recorded by revision.
    /// `None` parks the call until a newer revision is announced.
    fn read<V: Venue>(
        &mut self,
        venue: &V,
        registry: &request_context_registry::ContextRegistry,
    ) -> Result<Option<SessionHeaders>, Error> {
        if !registry.session_generation_live(self.generation) {
            return Err(Error::Revoked);
        }
        Ok(
            admit(self.floor, venue.session_bearer(self.generation)).map(|(headers, revision)| {
                self.revision = Some(revision);
                headers
            }),
        )
    }

    /// Whether a revision the venue reports would bind rather than park.
    fn wakes(&self, revision: Option<u64>) -> bool {
        revision.is_some_and(|revision| self.floor.is_none_or(|floor| revision > floor))
    }
}

/// Without `session-bearer` no managed call is ever bound: an uninhabited
/// Bearer makes every binding branch unreachable, so it compiles out.
#[cfg(not(feature = "session-bearer"))]
#[derive(Clone, Copy)]
enum Bearer {}

#[cfg(not(feature = "session-bearer"))]
impl Bearer {
    fn new(_: u64) -> Option<Self> {
        None
    }
    fn bound_revision(&self) -> Option<u64> {
        match *self {}
    }
    fn fence(&mut self) {
        match *self {}
    }
    fn forget_revision(&mut self) {
        match *self {}
    }
    fn current<V: Venue>(
        &self,
        _: &V,
        _: &request_context_registry::ContextRegistry,
    ) -> Result<Option<u64>, Error> {
        match *self {}
    }
    fn read<V: Venue>(
        &mut self,
        _: &V,
        _: &request_context_registry::ContextRegistry,
    ) -> Result<Option<SessionHeaders>, Error> {
        match *self {}
    }
    fn wakes(&self, _: Option<u64>) -> bool {
        match *self {}
    }
}

/// The Bind-time decision for one hook answer: bind these headers at this
/// revision, or park (None) until a revision above `floor` is announced.
/// Refused headers drop here and wipe themselves.
#[cfg(feature = "session-bearer")]
fn admit(floor: Option<u64>, answer: SessionBearer) -> Option<(SessionHeaders, u64)> {
    match answer {
        SessionBearer::Ready { headers, revision }
            if floor.is_none_or(|floor| revision > floor) =>
        {
            Some((headers, revision))
        }
        _ => None,
    }
}

/// The issue-time refusal of a Session-bound request in a build without the
/// `session-bearer` engine feature.
#[cfg(not(feature = "session-bearer"))]
const SESSION_BEARER_DISABLED: &str = "Session-bound requests require the session-bearer feature";

/// The issue-time refusal of a Session-bound Mutation group member.
#[cfg(all(feature = "session-bearer", feature = "http-mutation-barriers"))]
const SESSION_GROUP_REFUSAL: &str = "Session-bound requests cannot join a Mutation group";

fn bearer_refused(reason: Error) -> VenueError {
    VenueError::new(match reason {
        Error::Revoked => "Session retired",
        Error::State => "Session bearer is not ready",
        _ => "Session bearer header is refused",
    })
}

/// Insert the Bind packet's one copy of each session header at the venue's
/// declared placement, then re-check the limits over the whole packet (recipe,
/// signer and session headers). A name the packet already carries or an
/// overflow is refused, inserted copies wiped.
fn attach_session_headers(
    headers: &mut Vec<(&'static str, String)>,
    signer_headers: &[(String, String)],
    session: &SessionHeaders,
) -> Result<(), Error> {
    let taken = |name: &str| {
        headers
            .iter()
            .any(|(owned, _)| owned.eq_ignore_ascii_case(name))
            || signer_headers
                .iter()
                .any(|(owned, _)| owned.eq_ignore_ascii_case(name))
    };
    if session.entries().iter().any(|(name, _)| taken(name)) {
        return Err(Error::Invalid);
    }
    let inserted = session.entries().len();
    let at = match session.placement() {
        SessionPlacement::First => 0,
        SessionPlacement::After(anchor) => headers
            .iter()
            .position(|(owned, _)| owned.eq_ignore_ascii_case(anchor))
            .map_or(0, |index| index + 1),
    };
    for (offset, (name, value)) in session.entries().iter().enumerate() {
        headers.insert(at + offset, (*name, value.expose().to_owned()));
    }
    if crate::signing_headers::validate_packet(headers, signer_headers).is_err() {
        for (_, mut value) in headers.drain(at..at + inserted) {
            zeroize::Zeroize::zeroize(&mut value);
        }
        return Err(Error::Invalid);
    }
    Ok(())
}

#[cfg(feature = "session-bearer")]
fn is_authorization(name: &str) -> bool {
    name.eq_ignore_ascii_case("Authorization")
}

impl Managed {
    /// Whether `command` alone owns this request.
    #[cfg(feature = "cancel-split")]
    pub(super) fn is_for(&self, command: crate::CommandId) -> bool {
        matches!(self.lifecycle.context().owner(), Owner::Command { id, .. } if id == command)
    }

    fn validate(
        &self,
        registry: &request_context_registry::ContextRegistry,
        now: f64,
    ) -> Result<(), Error> {
        if !now.is_finite() {
            return Err(Error::Invalid);
        }
        if now >= self.lifecycle.deadline() {
            return Err(Error::TimedOut);
        }
        registry.validate(self.lifecycle.context(), now)
    }

    /// `validate` plus the session-egress retirement fence, for physical
    /// send steps only; responses and facts keep plain `validate`.
    fn validate_send(
        &self,
        registry: &request_context_registry::ContextRegistry,
        now: f64,
        provider_floor: u64,
    ) -> Result<(), Error> {
        self.validate_send_guarded(registry, now, provider_floor)
            .map(|_| ())
    }

    /// `validate_send`, keeping the host authority guards for the commitment it checks.
    fn validate_send_guarded(
        &self,
        registry: &request_context_registry::ContextRegistry,
        now: f64,
        provider_floor: u64,
    ) -> Result<request_context_registry::SendGuards, Error> {
        if self
            .recipe
            .as_ref()
            .is_some_and(|recipe| !recipe.provider_current(provider_floor))
        {
            return Err(Error::Revoked);
        }
        self.validate(registry, now)?;
        registry.validate_send_guarded(self.lifecycle.context(), now)
    }

    pub(super) fn delivery(&self) -> request_context_registry::Delivery {
        request_context_registry::Delivery {
            context: self.lifecycle.context().clone(),
            attempt: self.lifecycle.attempt(),
        }
    }

    pub(super) fn released_delivery(&self, delivery: &request_context_registry::Delivery) -> bool {
        self.delivery() == *delivery
            && self.lifecycle.release().is_some()
            && self.lifecycle.accepts_response()
    }

    #[cfg(feature = "dispatch-nonce")]
    fn has_nonce_state(&self) -> bool {
        self.recipe
            .as_ref()
            .is_some_and(|recipe| recipe.has_nonce_claim() || recipe.nonce.is_some())
    }

    #[cfg(feature = "dispatch-nonce")]
    #[inline(never)]
    fn claim(
        &mut self,
        permit: Permit,
        time: ReleaseTime,
        pacing: &mut crate::request_context::SendPacing,
        mut admission: ClaimAdmission<'_>,
        observation: ClaimObservation<'_>,
        handoff: &mut crate::request_context::ClaimHandoff<'_>,
    ) -> Result<Claim, Error> {
        let ClaimObservation {
            signing_release,
            nonce_stale,
        } = observation;
        let nonce = self
            .recipe
            .as_ref()
            .and_then(|recipe| recipe.nonce.as_ref());
        let has_nonce_claim = self
            .recipe
            .as_ref()
            .is_some_and(crate::signing_dispatch::Pending::has_nonce_claim);
        match (has_nonce_claim, nonce) {
            (true, Some(nonce)) => {
                let prepared = self.lifecycle.prepare_claim(permit, time, pacing);
                match prepared {
                    Ok(crate::request_context::group_lifecycle::ClaimPreparation::WaitUntil(
                        at,
                    )) => Ok(Claim::WaitUntil(at)),
                    Ok(crate::request_context::group_lifecycle::ClaimPreparation::Ready(draft)) => {
                        let admitted = match &mut admission {
                            ClaimAdmission::NonceUnscheduled(admit) => admit(draft.release()),
                            ClaimAdmission::Mutable(_) => Err(Error::Invalid),
                        };
                        let admission = admitted.and_then(|()| {
                            let release = *draft.release();
                            let observation =
                                crate::SigningRelease::new(release.signature, release.time)?;
                            let ready =
                                draft.admit(crate::request_context::Admission::Unscheduled)?;
                            Ok((observation, ready, release))
                        });
                        match admission {
                            Err(reason) => Err(reason),
                            Ok((observation, ready, release)) => {
                                *signing_release = Some(observation);
                                let mut ready = Some(ready);
                                let mut result = Err(Error::Revoked);
                                handoff(&mut |send| {
                                    let Some(ready) = ready.take() else {
                                        return false;
                                    };
                                    let mut refused = false;
                                    let committed = nonce.commit_release(|| {
                                        if !send() {
                                            refused = true;
                                            return false;
                                        }
                                        self.lifecycle.commit_claim(ready, pacing);
                                        true
                                    });
                                    result = match committed {
                                        Ok(true) => Ok(Claim::Released(release)),
                                        Ok(false) if refused => Err(Error::Revoked),
                                        Ok(false) => {
                                            *nonce_stale = true;
                                            Err(Error::Stale)
                                        }
                                        Err(_) => Err(Error::State),
                                    };
                                    result.is_ok()
                                });
                                result
                            }
                        }
                    }
                    Err(reason) => Err(reason),
                }
            }
            (true, None) | (false, Some(_)) => Err(Error::State),
            (false, None) => self.lifecycle.claim_with_handoff(
                permit,
                time,
                pacing,
                &mut |release| {
                    *signing_release =
                        Some(crate::SigningRelease::new(release.signature, release.time)?);
                    match &mut admission {
                        ClaimAdmission::Mutable(admit) => admit(release),
                        ClaimAdmission::NonceUnscheduled(admit) => {
                            admit(release)?;
                            Ok(crate::request_context::Admission::Unscheduled)
                        }
                    }
                },
                handoff,
            ),
        }
    }
}

#[cfg(feature = "dispatch-nonce")]
#[inline(never)]
fn validate_nonce_recipe(
    step: Option<&dyn crate::SignStep>,
    selected_claim: &Option<Option<std::sync::Arc<crate::nonce::ClaimAuthority>>>,
    nonce_unscheduled: bool,
    identities: &crate::signing::Identities,
    context: &Context,
) -> Result<Option<std::sync::Arc<crate::nonce::ClaimAuthority>>, Error> {
    let nonce_claim = step
        .and_then(|step| step.nonce_claim())
        .map(|claim| claim.authority());
    if nonce_claim.is_some() && !nonce_unscheduled {
        return Err(Error::Invalid);
    }
    if let Some(expected) = selected_claim {
        let matches = match (expected, &nonce_claim) {
            (None, None) => true,
            (Some(expected), Some(actual)) => std::sync::Arc::ptr_eq(expected, actual),
            _ => false,
        };
        if !matches {
            return Err(Error::Invalid);
        }
    }
    if let Some(authority) = &nonce_claim {
        let installed = match authority.selection.slot() {
            CredentialSlot::Primary => identities.primary.as_ref(),
            CredentialSlot::Secondary => identities.secondary.as_ref(),
        };
        if installed.is_none_or(|identity| !authority.matches_identity(identity))
            || context.credential() != Some(&authority.credential)
            || context.routing_intent() != authority.selection.intent()
        {
            return Err(Error::Invalid);
        }
    }
    Ok(nonce_claim)
}

impl<P> Cx<'_, P> {
    /// Whether the host has admitted this in-flight HTTP attempt for release.
    pub fn http_was_released(&self, request: RequestId) -> bool {
        self.io
            .core
            .managed_http
            .get(&request)
            .is_some_and(|managed| managed.lifecycle.release().is_some())
    }

    /// Queue semantic, unsigned HTTP work. Private recipes use the signed
    /// entry point; a missing signing recipe must never send an unsigned account
    /// request. Failure preserves the caller's continuation. With `bearer`, a
    /// request that would join a Mutation group is refused `Invalid` and its
    /// Plan fails "Session-bound requests cannot join a Mutation group".
    pub fn request_managed(
        &mut self,
        context: Context,
        bearer: Option<&Session>,
        method: Method,
        url: String,
        body: Option<String>,
        pending: P,
    ) -> Result<RequestId, (P, Error)> {
        self.queue_managed(
            context,
            bearer,
            method,
            url,
            body,
            ManagedRecipe::Unsigned(&[]),
            pending,
        )
    }

    /// Queue unsigned HTTP with static public codec headers. The existing
    /// managed boundary validates and snapshots them before allocating IDs.
    /// Credential-bearing contexts still require the signed entry point.
    #[allow(clippy::too_many_arguments)]
    pub fn request_managed_with_headers(
        &mut self,
        context: Context,
        bearer: Option<&Session>,
        method: Method,
        url: String,
        headers: &'static [(&'static str, &'static str)],
        body: Option<String>,
        pending: P,
    ) -> Result<RequestId, (P, Error)> {
        self.queue_managed(
            context,
            bearer,
            method,
            url,
            body,
            ManagedRecipe::Unsigned(headers),
            pending,
        )
    }

    /// Retain an unsigned recipe at creation; canonicalisation waits for route
    /// readiness. Mutations require command authority and a reconciliation codec
    /// before physical release; the engine owns their write evidence. A
    /// Session-bound group member is refused as in `request_managed`.
    #[allow(clippy::too_many_arguments)]
    pub fn request_signed_managed(
        &mut self,
        context: Context,
        bearer: Option<&Session>,
        method: Method,
        url: String,
        body: Option<String>,
        step: Box<dyn crate::SignStep>,
        pending: P,
    ) -> Result<RequestId, (P, Error)> {
        self.queue_managed(
            context,
            bearer,
            method,
            url,
            body,
            ManagedRecipe::Signed(step),
            pending,
        )
    }

    /// As `request_signed_managed`, recording the exact credential role of
    /// `selection` for `Engine::sign_meta`.
    #[cfg(feature = "sign-meta")]
    #[allow(clippy::too_many_arguments)]
    pub fn request_selected_managed(
        &mut self,
        context: Context,
        selection: &crate::credential_selection::Selection,
        bearer: Option<&Session>,
        method: Method,
        url: String,
        body: Option<String>,
        step: Box<dyn crate::SignStep>,
        pending: P,
    ) -> Result<RequestId, (P, Error)> {
        self.queue_managed(
            context,
            bearer,
            method,
            url,
            body,
            ManagedRecipe::Selected(step, *selection),
            pending,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_selected_read_managed(
        &mut self,
        context: Context,
        bearer: Option<&Session>,
        method: Method,
        url: String,
        body: Option<String>,
        step: Box<dyn crate::SignStep>,
        claim: Option<std::sync::Arc<crate::nonce::ClaimAuthority>>,
        pending: P,
    ) -> Result<RequestId, (P, Error)> {
        #[cfg(not(feature = "dispatch-nonce"))]
        {
            if claim.is_some() || step.nonce_claim().is_some() {
                return Err((pending, Error::Invalid));
            }
            self.queue_managed(
                context,
                bearer,
                method,
                url,
                body,
                ManagedRecipe::Signed(step),
                pending,
            )
        }
        #[cfg(feature = "dispatch-nonce")]
        self.queue_managed(
            context,
            bearer,
            method,
            url,
            body,
            ManagedRecipe::SelectedRead(step, claim),
            pending,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn queue_managed(
        &mut self,
        context: Context,
        bearer: Option<&Session>,
        method: Method,
        url: String,
        body: Option<String>,
        recipe: ManagedRecipe,
        pending: P,
    ) -> Result<RequestId, (P, Error)> {
        let startup = self.io.startup_issued(&pending);
        let leg = context.leg();
        #[cfg(feature = "http-plans")]
        let admission = match self.owned_http_admission(&context) {
            Ok(admission) => admission,
            Err(error) => {
                self.io.core.startup_causes.failed(
                    &mut crate::startup_causes::Delivery::new(startup, None),
                    &error.read_venue_error(),
                    true,
                );
                return Err((pending, error));
            }
        };
        // After admission, so a refused binding fails an owning Plan like any
        // other issue refusal.
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        let forbids_recipe = self.io.core.request_contexts.session_call(&context)
            && !matches!(&recipe, ManagedRecipe::Unsigned(_));
        #[cfg(not(all(feature = "serial-plans", feature = "session-bearer")))]
        let forbids_recipe = false;
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        let keyless_owner = context.owner();
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        let wire = if let ManagedRecipe::Unsigned(headers) = &recipe {
            self.io.core.request_contexts.prepare_keyless_wire(
                &context,
                method,
                &url,
                headers,
                body.as_deref(),
            )
        } else {
            Ok(None)
        };
        #[cfg(not(all(feature = "serial-plans", feature = "session-bearer")))]
        let wire: Result<Option<[u8; 32]>, Error> = Ok(None);
        let resolved = match &wire {
            Err(error) => Err(*error),
            Ok(_) if forbids_recipe => Err(Error::Invalid),
            Ok(_) => self.resolve_bearer(&context, bearer),
        };
        let generation = resolved.as_ref().ok().copied().flatten();
        // A group claims its members together, and that claim checks no
        // member's Bearer (R11, deferred to its first consumer), so a
        // Session-bound request cannot join a Mutation group. Decided first,
        // so it wins over a later expiry or capacity refusal; all are NotSent.
        #[cfg(all(feature = "session-bearer", feature = "http-mutation-barriers"))]
        let refusal = (generation.is_some()
            && self
                .io
                .core
                .request_contexts
                .validate_mutation_group_submission(&context)
                .is_ok_and(|group| group.is_some()))
        .then_some(SESSION_GROUP_REFUSAL);
        #[cfg(all(feature = "session-bearer", not(feature = "http-mutation-barriers")))]
        let refusal: Option<&'static str> = None;
        #[cfg(not(feature = "session-bearer"))]
        let refusal = bearer.is_some().then_some(SESSION_BEARER_DISABLED);
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        let complete = self
            .io
            .core
            .request_contexts
            .session_plan_call(&context)
            .is_some();
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        let refusal = refusal.or_else(|| {
            if forbids_recipe {
                Some(if complete {
                    "Session Plan Session calls cannot sign"
                } else {
                    "Keyless Session serial calls cannot sign"
                })
            } else if wire.is_err() {
                Some(if complete {
                    "Session Plan resend changed its request"
                } else {
                    "Keyless serial resend changed its request"
                })
            } else if self
                .io
                .core
                .request_contexts
                .keyless_session(context.owner())
                .is_some()
                && resolved.is_err()
            {
                Some(if complete {
                    "Session Plan call requires its admitted Session"
                } else {
                    "Keyless serial call requires its admitted Session"
                })
            } else {
                None
            }
        });
        let result = match resolved {
            Ok(_) if refusal.is_some() => Err((pending, Error::Invalid)),
            Ok(bearer) => self.queue_managed_admitted(
                context,
                bearer,
                method,
                url,
                body,
                recipe,
                pending,
                #[cfg(feature = "http-plans")]
                admission.as_ref(),
            ),
            Err(error) => Err((pending, error)),
        };
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        if result.is_ok()
            && let Ok(Some(fingerprint)) = wire
        {
            self.io
                .core
                .request_contexts
                .commit_keyless_wire(keyless_owner, leg, fingerprint);
        }
        #[cfg(feature = "http-plans")]
        if let (Some(admission), Err((_, error))) = (admission.as_ref(), &result) {
            self.fail_owned_admission(admission, *error, refusal);
        }
        #[cfg(feature = "session-bearer")]
        match (generation, &result) {
            (Some(generation), Ok(_)) => self
                .io
                .core
                .request_contexts
                .bind_leg_bearer(leg, generation),
            (Some(generation), Err(_)) => self.io.drop_empty_bearer_bound(generation),
            _ => {}
        }
        #[cfg(not(feature = "session-bearer"))]
        let _ = (leg, generation);
        if let Err((_, error)) = &result {
            self.io.core.startup_causes.failed(
                &mut crate::startup_causes::Delivery::new(startup, None),
                &error.read_venue_error(),
                true,
            );
        }
        result
    }

    /// Binding grants nothing: issuer and liveness only, never session scope.
    /// A same-leg retry or resend inherits the leg's binding. Index storage is
    /// reserved here, before any effect.
    #[cfg(feature = "session-bearer")]
    fn resolve_bearer(
        &mut self,
        context: &Context,
        bearer: Option<&Session>,
    ) -> Result<Option<u64>, Error> {
        let registry = &self.io.core.request_contexts;
        #[cfg(feature = "serial-plans")]
        if let Some(root) =
            registry.validate_keyless_session(context.owner(), &self.io.core.identities)?
        {
            let actual = bearer.ok_or(Error::Revoked)?;
            if registry.validate_session(actual)? != root {
                return Err(Error::Revoked);
            }
        }
        let generation = match bearer {
            Some(session) => Some(registry.validate_session(session)?),
            None => match registry.leg_bearer(context) {
                Some(generation) if !registry.session_generation_live(generation) => {
                    return Err(Error::Revoked);
                }
                generation => generation,
            },
        };
        #[cfg(feature = "serial-plans")]
        if let Some((seeded, _)) = registry.plan_session_seed(context)
            && generation != Some(seeded)
        {
            return Err(Error::Revoked);
        }
        if let Some(generation) = generation {
            self.io.core.request_contexts.reserve_leg_bearer()?;
            self.io.reserve_bearer_bound(generation)?;
        }
        Ok(generation)
    }

    /// Without `session-bearer`, any Session binding is refused before any
    /// effect; an owning Plan names the reason.
    #[cfg(not(feature = "session-bearer"))]
    fn resolve_bearer(
        &mut self,
        _: &Context,
        bearer: Option<&Session>,
    ) -> Result<Option<u64>, Error> {
        match bearer {
            Some(_) => Err(Error::Invalid),
            None => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn queue_managed_admitted(
        &mut self,
        context: Context,
        bearer: Option<u64>,
        method: Method,
        url: String,
        body: Option<String>,
        recipe: ManagedRecipe,
        pending: P,
        #[cfg(feature = "http-plans")] admission: Option<&request_context_registry::OwnedAdmission>,
    ) -> Result<RequestId, (P, Error)> {
        match self.core().queue_managed_admitted(
            context,
            bearer,
            method,
            url,
            body,
            recipe,
            #[cfg(feature = "http-plans")]
            admission,
        ) {
            Ok(request) => {
                let startup = (self.io.startup_reads)(&pending);
                self.io.pending.insert(
                    request,
                    PendingHttp {
                        #[cfg(not(target_arch = "wasm32"))]
                        budget_write_owned: self.io.core.budget_write_owned(),
                        #[cfg(not(feature = "order-locks"))]
                        asked: self.now,
                        startup,
                        value: pending,
                        auth: None,
                    },
                );
                Ok(request)
            }
            Err(error) => Err((pending, error)),
        }
    }
}

impl crate::engine::CoreCx<'_> {
    /// The venue-independent body of `Cx::queue_managed_admitted`, compiled once.
    #[cfg_attr(feature = "dispatch-nonce", inline(never))]
    #[allow(clippy::too_many_arguments)]
    fn queue_managed_admitted(
        &mut self,
        context: Context,
        bearer: Option<u64>,
        method: Method,
        url: String,
        body: Option<String>,
        recipe: ManagedRecipe,
        #[cfg(feature = "http-plans")] admission: Option<&request_context_registry::OwnedAdmission>,
    ) -> Result<RequestId, Error> {
        let request_class = if context.operation() == Operation::Read
            && bearer.is_some()
            && context.request_class() == crate::request_budget::RequestClass::Discovery
        {
            crate::request_budget::RequestClass::Read
        } else {
            context.request_class()
        };
        let class_deadline = context.background_deadline(request_class);
        if self.now >= class_deadline {
            return Err(Error::TimedOut);
        }
        #[cfg(feature = "sign-meta")]
        let mut explicit = None;
        let (step, public_headers, selected_claim) = match recipe {
            ManagedRecipe::Unsigned(headers) => (
                None,
                headers,
                None::<Option<std::sync::Arc<crate::nonce::ClaimAuthority>>>,
            ),
            ManagedRecipe::Signed(step) => (Some(step), &[][..], None),
            #[cfg(feature = "dispatch-nonce")]
            ManagedRecipe::SelectedRead(step, claim) => (Some(step), &[][..], Some(claim)),
            #[cfg(feature = "sign-meta")]
            ManagedRecipe::Selected(step, selection) => {
                explicit = Some(selection);
                (Some(step), &[][..], None)
            }
        };
        self.io
            .core
            .request_contexts
            .validate_send(&context, self.now)?;
        #[cfg(feature = "http-mutation-barriers")]
        let group = {
            let key = self
                .io
                .core
                .request_contexts
                .validate_mutation_group_submission(&context)?;
            key.map(|key| Box::new(mutation_group::Member::new(key)))
        };
        self.io.core.http_pacing.check(context.pacing(), self.now)?;
        #[cfg(feature = "release-domains")]
        self.io
            .core
            .domain_admits(context.operation(), context.pacing(), {
                #[cfg(feature = "http-mutation-barriers")]
                let grouped = group.is_some();
                #[cfg(not(feature = "http-mutation-barriers"))]
                let grouped = false;
                grouped
            })?;
        #[cfg(feature = "dispatch-nonce")]
        let nonce_claim = validate_nonce_recipe(
            step.as_deref(),
            &selected_claim,
            self.io.core.nonce_unscheduled && self.io.core.nonce_enabled,
            &self.io.core.identities,
            &context,
        )?;
        #[cfg(not(feature = "dispatch-nonce"))]
        let nonce_claim = {
            let nonce_claim = step
                .as_ref()
                .and_then(|step| step.nonce_claim())
                .map(|claim| claim.authority());
            if nonce_claim.is_some() && !self.io.core.nonce_unscheduled {
                return Err(Error::Invalid);
            }
            if let Some(expected) = selected_claim {
                let matches = match (&expected, &nonce_claim) {
                    (None, None) => true,
                    (Some(expected), Some(actual)) => std::sync::Arc::ptr_eq(expected, actual),
                    _ => false,
                };
                if !matches {
                    return Err(Error::Invalid);
                }
            }
            if nonce_claim.is_some() {
                return Err(Error::Invalid);
            }
            nonce_claim
        };
        #[cfg(feature = "sign-meta")]
        let role = sign_role(nonce_claim.as_deref(), explicit, &context)?;
        if context.credential().is_some() != step.is_some() {
            return Err(Error::Invalid);
        }
        if self.io.core.managed_http.len() >= 256 {
            return Err(Error::Capacity);
        }
        // Public codec declarations are captured exactly once. Validate borrowed
        // bytes before allocating IDs or publishing any preparation resource.
        let headers = step
            .as_ref()
            .map_or(public_headers, |step| step.unsigned_http_headers());
        // On a bound request the engine alone sets `Authorization`, and it is
        // never routed to explicit public egress. Unbound requests are unchanged.
        if crate::signing_headers::validate_unsigned(headers).is_err() {
            return Err(Error::Invalid);
        }
        #[cfg(feature = "session-bearer")]
        if bearer.is_some()
            && (headers.iter().any(|(name, _)| is_authorization(name)) || context.route().is_some())
        {
            return Err(Error::Invalid);
        }
        let headers = headers
            .iter()
            .map(|&(name, value)| (name, value.to_owned()))
            .collect();
        // Preflight both namespaces before committing either. An admission
        // refusal must not partially allocate a request, generation or timer.
        #[cfg(feature = "http-plans")]
        let needs_ids = admission.is_none();
        #[cfg(not(feature = "http-plans"))]
        let needs_ids = true;
        if needs_ids
            && (!self.io.core.next_id.available(3)
                || (step.is_some() && !self.io.core.signing.available_id()))
        {
            return Err(Error::Capacity);
        }
        #[cfg(feature = "dispatch-nonce")]
        if let Some(authority) = &nonce_claim
            && authority.bind_once().is_err()
        {
            return Err(Error::Invalid);
        }
        #[cfg(feature = "http-plans")]
        let (request, generation, timer, deadline) = if let Some(admission) = admission {
            if !self.now.is_finite() || self.now >= admission.deadline {
                return Err(Error::TimedOut);
            }
            (
                admission.attempt.request,
                admission.attempt.generation,
                admission.timer,
                admission.deadline,
            )
        } else {
            let ids = self.io.reserve_ids(3).expect("preflighted HTTP identities");
            (
                RequestId(ids.start),
                ids.start + 1,
                TimerId(ids.start + 2),
                context.deadline(),
            )
        };
        #[cfg(not(feature = "http-plans"))]
        let (request, generation, timer, deadline) = {
            let ids = self.io.reserve_ids(3).expect("preflighted HTTP identities");
            (
                RequestId(ids.start),
                ids.start + 1,
                TimerId(ids.start + 2),
                context.deadline(),
            )
        };
        let deadline = deadline.min(class_deadline);
        let http = HttpRequest {
            id: request,
            method,
            route: context.route(),
            timeout_ms: Some((deadline - self.now).ceil().max(1.) as u32),
            url,
            headers,
            signer_headers: vec![],
            body,
        };
        let signing_attempt = if let Some(step) = step {
            #[cfg(feature = "http-plans")]
            let attempt = admission
                .and_then(|admission| admission.signing)
                .unwrap_or_else(|| self.io.core.signing.next_id());
            #[cfg(not(feature = "http-plans"))]
            let attempt = self.io.core.signing.next_id();
            if let Err(error) = self.io.core.signing.stage_managed(
                attempt,
                Action::Http(http.clone()),
                step,
                self.now,
                deadline,
                nonce_claim,
            ) {
                return Err(
                    if matches!(
                        error,
                        crate::signing::SignError::InvalidRequest
                            | crate::signing::SignError::MissingKey
                    ) {
                        Error::Invalid
                    } else {
                        Error::Capacity
                    },
                );
            }
            Some(attempt)
        } else {
            None
        };
        if let Err(error) = self
            .io
            .core
            .request_contexts
            .register_attempt(&context, request, self.now)
        {
            if signing_attempt.is_some() {
                self.io.core.signing.remove_request(request);
            }
            return Err(error);
        }
        #[cfg(feature = "http-plans")]
        if let Some(admission) = admission {
            self.io
                .core
                .request_contexts
                .commit_owned_admission(admission);
        }
        #[cfg(feature = "session-bearer")]
        let intent = match (bearer, context.routing_intent()) {
            (Some(_), RoutingIntent::Public) => RoutingIntent::Primary,
            (_, intent) => intent,
        };
        #[cfg(not(feature = "session-bearer"))]
        let intent = context.routing_intent();
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        let floor = self
            .io
            .core
            .request_contexts
            .plan_session_seed(&context)
            .map(|(_, floor)| floor);
        let managed_bearer = bearer.and_then(Bearer::new);
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        let managed_bearer = managed_bearer.map(|mut bearer| {
            bearer.floor = floor;
            bearer
        });
        let mut lifecycle = Lifecycle::with_deadline(
            context,
            Attempt {
                request,
                generation,
            },
            self.now,
            deadline,
        )
        .expect("validated physical HTTP window");
        lifecycle.set_request_class(request_class);
        let preparation = lifecycle.preparation();
        #[cfg(target_arch = "wasm32")]
        let request_class = lifecycle.request_class() as u8;
        #[cfg(feature = "release-domains")]
        self.io.core.domain_accept(
            request,
            lifecycle.context().operation(),
            lifecycle.context().pacing(),
        );
        self.io.core.managed_http.insert(
            request,
            Managed {
                websocket: None,
                lifecycle,
                original: http.clone(),
                timer,
                response_started: false,
                signing_attempt,
                recipe: None,
                intent,
                bearer: managed_bearer,
                #[cfg(feature = "http-mutation-barriers")]
                group,
                waiting_route: None,
                #[cfg(feature = "sign-meta")]
                role,
                #[cfg(not(target_arch = "wasm32"))]
                signing_authority: None,
            },
        );
        #[cfg(feature = "session-bearer")]
        if let Some(generation) = bearer
            && let Some(bound) = self.io.core.bearer_bound_mut(generation)
        {
            bound.push(request);
        }
        self.io.core.timers.insert(timer, Default::default());
        self.io.core.actions.push(Action::SetTimer {
            timer,
            at_ms: deadline,
        });
        // A leg in flight owns the execution deadline through its own timer.
        self.io.rearm_execution_timer();
        self.io
            .core
            .actions
            .push(Action::ManagedHttp(Box::new(HttpAction::Prepare {
                #[cfg(target_arch = "wasm32")]
                request_class,
                preparation,
                intent,
                request: http,
            })));
        Ok(request)
    }
}

impl<P> Io<P> {
    pub(super) fn managed_response_live(
        &self,
        request: RequestId,
        token: Preparation,
        now: f64,
    ) -> bool {
        self.core.managed_http.get(&request).is_some_and(|managed| {
            managed.lifecycle.preparation() == token
                && managed.lifecycle.accepts_response()
                && managed.validate(&self.core.request_contexts, now).is_ok()
        })
    }

    #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
    pub(super) fn serial_session_revision(
        &self,
        delivery: &request_context_registry::Delivery,
    ) -> Result<(u64, u64), Error> {
        let managed = self
            .core
            .managed_http
            .get(&delivery.attempt.request)
            .ok_or(Error::Revoked)?;
        if !managed.released_delivery(delivery) {
            return Err(Error::Revoked);
        }
        let bearer = managed.bearer.ok_or(Error::Invalid)?;
        if !self
            .core
            .request_contexts
            .session_generation_live(bearer.generation)
        {
            return Err(Error::Revoked);
        }
        Ok((
            bearer.generation,
            bearer.bound_revision().ok_or(Error::State)?,
        ))
    }

    #[inline]
    pub(super) fn retire_http_leg(&mut self, context: &Context) {
        self.core_io().retire_http_leg(context)
    }

    pub(super) fn managed_preparation(&self, request: RequestId) -> Option<Preparation> {
        Some(
            self.core
                .managed_http
                .get(&request)?
                .lifecycle
                .preparation(),
        )
    }

    /// A sealed physical Plan owner: clear its timer and unsent work.
    #[cfg(feature = "http-plans")]
    #[inline]
    // Only some feature combinations call this.
    #[cfg_attr(feature = "http-plans", allow(dead_code))]
    pub(super) fn retire_physical_owner(&mut self, owner: Owner, requests: Vec<RequestId>) {
        self.core_io().retire_physical_owner(owner, requests)
    }

    pub(super) fn retire_http_owner(&mut self, owner: Owner) {
        let requests = self
            .core
            .managed_http
            .iter()
            .filter_map(|(request, managed)| {
                (managed.lifecycle.context().owner() == owner).then_some(*request)
            })
            .collect::<Vec<_>>();
        for request in requests {
            self.discard_managed(request);
        }
    }

    #[cfg(feature = "session-bearer")]
    #[inline]
    pub(super) fn bearer_bound_len(&self, generation: u64) -> usize {
        self.core_ref().bearer_bound_len(generation)
    }

    #[cfg(feature = "session-bearer")]
    fn reserve_bearer_bound(&mut self, generation: u64) -> Result<(), Error> {
        if self.core.bearer_bound_mut(generation).is_none() {
            self.core
                .bearer_bound
                .try_reserve(1)
                .map_err(|_| Error::Capacity)?;
            self.core.bearer_bound.push((generation, Vec::new()));
        }
        self.core
            .bearer_bound_mut(generation)
            .expect("reserved above")
            .try_reserve(1)
            .map_err(|_| Error::Capacity)
    }

    #[cfg(feature = "session-bearer")]
    #[inline]
    fn drop_empty_bearer_bound(&mut self, generation: u64) {
        self.core_io().drop_empty_bearer_bound(generation)
    }

    /// Queue every unreleased packet bound to a retired generation for a typed
    /// failure after the current callback; released packets still deliver.
    #[cfg(feature = "session-bearer")]
    pub(super) fn fence_bearer_generation(&mut self, generation: u64) {
        let Some(index) = self
            .core
            .bearer_bound
            .iter()
            .position(|(bound, _)| *bound == generation)
        else {
            return;
        };
        for request in self.core.bearer_bound.swap_remove(index).1 {
            if let Some(managed) = self.core.managed_http.get(&request)
                && managed.lifecycle.release().is_none()
            {
                self.core
                    .bearer_fenced
                    .push(managed.lifecycle.preparation());
            }
        }
    }

    pub(super) fn discard_managed(&mut self, request: RequestId) -> Option<PendingHttp<P>> {
        self.discard_managed_with_cancel(request, None)
    }

    fn discard_managed_with_cancel(
        &mut self,
        request: RequestId,
        cancel: Option<Action>,
    ) -> Option<PendingHttp<P>> {
        if !self.core_io().discard_managed_state(request, cancel) {
            return None;
        }
        self.pending.remove(&request)
    }
}

impl crate::engine::CoreIo<'_> {
    pub(super) fn retire_http_leg(&mut self, context: &Context) {
        let requests = self
            .core
            .managed_http
            .iter()
            .filter_map(|(request, managed)| {
                (managed.lifecycle.context().leg() == context.leg()
                    && managed.lifecycle.context().owner() == context.owner())
                .then_some(*request)
            })
            .collect::<Vec<_>>();
        for request in requests {
            self.discard_managed(request);
        }
    }

    pub(super) fn retire_native_independent_request(&mut self, request: RequestId) -> bool {
        let mut unsent = self
            .core
            .actions
            .iter()
            .any(|action| matches!(action, Action::Http(packet) if packet.id == request));
        self.pending.discard(request);
        self.core.streams.remove(&request);
        self.core.incoming.remove(&request);
        #[cfg(feature = "order-locks")]
        self.core.order_read_tokens.remove(&request);
        if let Some(signing) = self.core.signing.remove_request(request) {
            unsent = true;
            self.core.actions.push(Action::ClearTimer {
                timer: signing.timer,
            });
        }
        self.core.actions.retain(|action| match action {
            Action::Http(packet) => packet.id != request,
            Action::SignedOutbound { outbound, .. } => {
                !matches!(&**outbound, Action::Http(packet) if packet.id == request)
            }
            _ => true,
        });
        unsent
    }

    pub(super) fn retire_http_command(&mut self, command: CommandId) {
        let requests = self
            .core
            .request_contexts
            .native_independent_requests(command)
            .to_vec();
        for request in requests {
            self.retire_native_independent_request(request);
        }

        #[cfg(feature = "http-plans")]
        if let Some(timer) = self.core.request_contexts.plan_timer(command) {
            self.core.timers.remove(&timer);
            self.core.actions.retain(|action| !matches!(action, Action::SetTimer { timer: previous, .. } if *previous == timer));
            self.core.actions.push(Action::ClearTimer { timer });
        }
        let requests = self.core.managed_http.iter().filter_map(|(request, managed)| {
            matches!(managed.lifecycle.context().owner(), Owner::Command {id, ..} if id == command)
                .then_some(*request)
        }).collect::<Vec<_>>();
        for request in requests {
            self.discard_managed(request);
        }
    }

    /// An engine-owned retirement of a write Preflight before its first send:
    /// discard its in-flight reads only when every attempt it holds is one and
    /// the failure seal will then hold, so no venue read is dropped unanswered.
    #[cfg(feature = "http-plans")]
    pub(super) fn discard_unsent_preflight_reads(
        &mut self,
        preflight: &crate::request_context::Preflight,
    ) {
        let Owner::Command { id: command, .. } = preflight.owner() else {
            return;
        };
        let owned = |managed: &Managed| matches!(managed.lifecycle.context().owner(), Owner::Command { id, .. } if id == command);
        if self.core.managed_http.values().any(|managed| {
            owned(managed) && managed.lifecycle.context().operation() != Operation::Read
        }) {
            return;
        }
        let requests = self
            .core
            .managed_http
            .iter()
            .filter_map(|(request, managed)| owned(managed).then_some(*request))
            .collect::<Vec<_>>();
        if requests.is_empty()
            || !self
                .core
                .request_contexts
                .unsent_preflight_sealable(preflight, requests.len())
        {
            return;
        }
        for request in requests {
            self.discard_managed(request);
        }
    }

    #[cfg(feature = "http-plans")]
    /// A sealed physical Plan owner: clear its timer and the requests listed
    /// before the seal (one already settled since then is simply skipped).
    pub(super) fn retire_physical_owner(&mut self, owner: Owner, requests: Vec<RequestId>) {
        if let Some(timer) = self.core.request_contexts.physical_plan_timer(owner) {
            self.core.timers.remove(&timer);
            self.core.actions.retain(|action| !matches!(action, Action::SetTimer { timer: previous, .. } if *previous == timer));
            self.core.actions.push(Action::ClearTimer { timer });
        }
        for request in requests {
            self.discard_managed(request);
        }
    }

    /// Unsent legs of an execution with no live owner get no send right.
    pub(super) fn revoke_unsent_execution_legs(&mut self) {
        let revoked = self
            .core
            .managed_http
            .iter()
            .filter(|(_, managed)| {
                matches!(
                    managed.lifecycle.context().owner(),
                    crate::request_context::Owner::Execution { .. }
                ) && managed.lifecycle.release().is_none()
                    && !self
                        .core
                        .request_contexts
                        .execution_live(managed.lifecycle.context())
            })
            .map(|(request, _)| *request)
            .collect::<Vec<_>>();
        for request in revoked {
            self.discard_managed(request);
        }
    }

    #[cfg(feature = "session-bearer")]
    // Only some feature combinations call this.
    #[cfg_attr(feature = "session-bearer", allow(dead_code))]
    #[inline]
    pub(super) fn bearer_bound_len(&self, generation: u64) -> usize {
        self.core_ref().bearer_bound_len(generation)
    }

    #[cfg(feature = "session-bearer")]
    fn drop_empty_bearer_bound(&mut self, generation: u64) {
        self.core
            .bearer_bound
            .retain(|(bound, requests)| *bound != generation || !requests.is_empty());
    }

    fn take_managed_with_cancel(
        &mut self,
        request: RequestId,
        cancel: Option<Action>,
    ) -> Option<Managed> {
        let managed = self.core.managed_http.remove(&request)?;
        #[cfg(feature = "release-domains")]
        self.core.domain_advance(request);
        #[cfg(feature = "session-bearer")]
        self.core
            .bearer_parked
            .retain(|(_, parked)| *parked != request);
        #[cfg(feature = "session-bearer")]
        if let Some(bearer) = managed.bearer
            && let Some(bound) = self.core.bearer_bound_mut(bearer.generation())
        {
            bound.retain(|id| *id != request);
            self.drop_empty_bearer_bound(bearer.generation());
        }
        #[cfg(feature = "http-mutation-barriers")]
        if managed.group.is_some() {
            self.core.actions.retain(|action| !matches!(action,
                Action::ManagedHttp(action) if matches!(action.as_ref(), HttpAction::BindGroup { members, .. }
                    if members.iter().any(|member| member.preparation.attempt().request == request))));
        }
        self.core
            .request_contexts
            .retire_attempt(managed.lifecycle.context(), request);
        self.rearm_execution_timer();
        self.core.signing.remove_request(request);
        self.core.timers.remove(&managed.timer);
        self.core.actions.push(Action::ClearTimer {
            timer: managed.timer,
        });
        self.core.actions.push(cancel.unwrap_or_else(|| {
            Action::ManagedHttp(Box::new(HttpAction::Cancel {
                preparation: managed.lifecycle.preparation(),
                signing: managed.signing_attempt,
            }))
        }));
        Some(managed)
    }
}

impl crate::engine::CoreIoRef<'_> {
    #[cfg(feature = "session-bearer")]
    // Only some feature combinations call this.
    #[cfg_attr(feature = "session-bearer", allow(dead_code))]
    pub(super) fn bearer_bound_len(&self, generation: u64) -> usize {
        self.core
            .bearer_bound
            .iter()
            .find(|(bound, _)| *bound == generation)
            .map_or(0, |(_, requests)| requests.len())
    }
}

#[cfg(not(feature = "http-mutation-barriers"))]
impl<V: Venue> Engine<V> {
    pub fn http_group_pending(&self, _: &crate::request_context::GroupPermit) -> bool {
        false
    }
    pub fn claim_http_group(
        &mut self,
        _: f64,
        _: crate::request_context::GroupPermit,
    ) -> Result<crate::request_context::GroupClaim, Error> {
        Err(Error::Invalid)
    }
}

impl crate::engine::CoreIo<'_> {
    pub(super) fn discard_managed(&mut self, request: RequestId) -> bool {
        self.discard_managed_with_cancel(request, None)
    }

    fn discard_managed_with_cancel(&mut self, request: RequestId, cancel: Option<Action>) -> bool {
        if !self.discard_managed_state(request, cancel) {
            return false;
        }
        self.pending.discard(request)
    }

    /// Everything a discard removes except the pending itself.
    fn discard_managed_state(&mut self, request: RequestId, cancel: Option<Action>) -> bool {
        let Some(managed) = self.take_managed_with_cancel(request, cancel) else {
            return false;
        };
        if managed.lifecycle.context().operation() == Operation::Mutation
            && managed.lifecycle.release().is_some()
        {
            self.core.http_responses.retire(request);
        } else {
            self.core.http_responses.remove(request);
        }
        self.core.streams.remove(&request);
        self.core.incoming.remove(&request);
        #[cfg(feature = "order-locks")]
        self.core.order_read_tokens.remove(&request);
        true
    }
}

impl<V: Venue> Engine<V> {
    /// Hands the host the authority guards signing `attempt` holds (TEAL-872), to keep with the
    /// signing work until that work itself ends. A host running its signer apart from the engine
    /// (a spawned task) must: a discard here ends the request at once, while an aborted task's
    /// poll already running still signs, so the guards held here would let a revocation return
    /// first. Empty when the attempt holds none.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn take_signing_authority(&mut self, attempt: RequestId) -> crate::engine::SigningLease {
        crate::engine::SigningLease(
            self.io
                .core
                .managed_http
                .values_mut()
                .find(|managed| managed.signing_attempt == Some(attempt))
                .and_then(|managed| managed.signing_authority.take())
                .unwrap_or_default(),
        )
    }

    /// Read priority and account evidence are available after the venue callback
    /// has attached its Pending value and AccountReadScope. Narrow before any
    /// preparation leaves the engine; retries keep the same original ceiling.
    pub(super) fn apply_account_read_budgets(&mut self, now: f64, from: usize) {
        let mut index = from;
        while index < self.io.core.actions.len() {
            let token = match &self.io.core.actions[index] {
                Action::ManagedHttp(action) => match action.as_ref() {
                    HttpAction::Prepare { preparation, .. } => Some(*preparation),
                    _ => None,
                },
                _ => None,
            };
            index += 1;
            let Some(token) = token else { continue };
            let request = token.attempt().request;
            let account = self.io.pending.get(&request).is_some_and(|pending| {
                pending.auth.is_some()
                    || matches!(
                        self.venue.http_read_class(&pending.value),
                        HttpReadClass::Critical | HttpReadClass::Reconciliation
                    )
            });
            let Some(managed) = self.io.core.managed_http.get_mut(&request) else {
                continue;
            };
            if managed.lifecycle.preparation() != token
                || managed.lifecycle.context().operation() != Operation::Read
            {
                continue;
            }
            if account {
                managed.lifecycle.narrow_account_read();
            }
            #[cfg(target_arch = "wasm32")]
            let class = managed.lifecycle.request_class();
            let deadline = managed.lifecycle.deadline();
            let timer = managed.timer;
            let timeout = (deadline - now).ceil().max(1.) as u32;
            managed.original.timeout_ms =
                Some(managed.original.timeout_ms.unwrap_or(u32::MAX).min(timeout));
            for action in self.io.core.actions.iter_mut() {
                match action {
                    Action::SetTimer { timer: id, at_ms } if *id == timer => *at_ms = deadline,
                    Action::ManagedHttp(action) => {
                        if let HttpAction::Prepare {
                            preparation,
                            request: http,
                            #[cfg(target_arch = "wasm32")]
                            request_class,
                            ..
                        } = action.as_mut()
                            && *preparation == token
                        {
                            http.timeout_ms =
                                Some(http.timeout_ms.unwrap_or(u32::MAX).min(timeout));
                            #[cfg(target_arch = "wasm32")]
                            {
                                *request_class = class as u8;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if now >= deadline {
                self.io.core.actions.remove(index - 1);
                self.expire_http_timer(now, &Event::TimerFired { timer });
                index = from;
            }
        }
    }

    /// Closed diagnostic label for this exact live preparation; no send authority.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn http_request_class(
        &self,
        token: Preparation,
    ) -> Option<crate::request_budget::RequestClass> {
        self.http_preparation_pending(token).then(|| {
            self.io.core.managed_http[&token.attempt().request]
                .lifecycle
                .request_class()
        })
    }

    /// Read prerequisites of a write spend the host's write reserve, not its read allowance.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn http_request_write_owned(&self, token: Preparation) -> bool {
        self.http_preparation_pending(token)
            && self
                .io
                .core
                .managed_http
                .get(&token.attempt().request)
                .is_some_and(|managed| {
                    self.io
                        .core
                        .request_contexts
                        .write_owned(managed.lifecycle.context().owner())
                        || self
                            .io
                            .pending
                            .get(&token.attempt().request)
                            .is_some_and(|pending| {
                                self.venue
                                    .http_budget_write_owned(&pending.value)
                                    .unwrap_or(pending.budget_write_owned)
                            })
                })
    }

    /// Descriptive command ownership for host-side caller fences; grants no send authority.
    pub fn http_command_owner(&self, request: crate::RequestId) -> Option<crate::CommandId> {
        self.io.core.managed_http.get(&request).and_then(|managed| {
            match managed.lifecycle.context().owner() {
                Owner::Command { id, .. } => Some(id),
                _ => None,
            }
        })
    }

    /// Command owners of a mutation, including observers of shared writes. The venue
    /// names the owner of an unmanaged one.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn http_write_commands(&self, request: crate::RequestId) -> Vec<crate::CommandId> {
        let Some(managed) = self.io.core.managed_http.get(&request) else {
            return self
                .io
                .pending
                .get(&request)
                .and_then(|pending| self.venue.http_write_command(&pending.value))
                .into_iter()
                .collect();
        };
        let context = managed.lifecycle.context();
        if context.operation() != Operation::Mutation {
            return Vec::new();
        }
        match context.owner() {
            Owner::Command { id, .. } => vec![id],
            #[cfg(all(feature = "http-plans", feature = "order-locks"))]
            owner @ Owner::Execution { .. } => {
                self.io.core.request_contexts.physical_observers(owner)
            }
            _ => Vec::new(),
        }
    }

    /// Whether `request` is an order write that names no command, so no command's check can reach it.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn http_write_unnamed(&self, request: crate::RequestId) -> bool {
        let writes = match self.io.core.managed_http.get(&request) {
            Some(managed) => managed.lifecycle.context().operation() == Operation::Mutation,
            None => self.io.pending.get(&request).is_some_and(|pending| {
                self.venue
                    .http_budget_write_owned(&pending.value)
                    .unwrap_or(pending.budget_write_owned)
            }),
        };
        writes && self.http_write_commands(request).is_empty()
    }

    pub fn http_read_class(&self, request: crate::RequestId) -> super::HttpReadClass {
        self.io
            .pending
            .get(&request)
            .map_or(super::HttpReadClass::Normal, |pending| {
                self.venue.http_read_class(&pending.value)
            })
    }

    /// Hosts check this before inserting an asynchronous prepared resource.
    /// A duplicate/late completion must not overwrite its replacement.
    pub fn http_preparation_pending(&self, token: Preparation) -> bool {
        if self.failed() {
            return false;
        }
        self.io
            .core
            .managed_http
            .get(&token.attempt().request)
            .is_some_and(|managed| managed.lifecycle.expects_preparation(token))
    }

    /// The call is parked on its Session until the venue announces a Bearer.
    #[cfg(all(feature = "session-bearer", any(test, feature = "test-support")))]
    pub(crate) fn http_bearer_parked(&self, request: crate::RequestId) -> bool {
        self.io
            .core
            .bearer_parked
            .iter()
            .any(|(_, parked)| *parked == request)
    }

    /// Preparation is a host resource, never evidence of transport dispatch.
    pub fn http_prepared(&mut self, now: f64, token: Preparation, prepared: Prepared) {
        self.assert_live();
        if !self.http_preparation_pending(token) {
            return;
        }
        self.io.core.dispatch_now = now;
        self.expire_read_roots(now);
        let request = token.attempt().request;
        let Some(managed) = self.io.core.managed_http.get_mut(&request) else {
            return;
        };
        if managed.lifecycle.preparation() != token {
            return;
        }
        let prepared_result = managed
            .validate_send(
                &self.io.core.request_contexts,
                now,
                self.io.core.signing.provider_floor(),
            )
            .and_then(|()| {
                if prepared.expires_at.is_some_and(|at| at <= now) {
                    return Err(Error::TimedOut);
                }
                managed.lifecycle.prepared(token, prepared)
            });
        #[cfg(feature = "http-mutation-barriers")]
        if managed.group.is_some() {
            match prepared_result {
                Ok(()) => self.pump_mutation_group(now, request),
                Err(Error::State) => {}
                Err(error) => self.http_preparation_failed(
                    now,
                    token,
                    error,
                    VenueError::new("HTTP group route failed"),
                ),
            }
            return;
        }
        if prepared_result.is_ok() && managed.signing_attempt.is_some() {
            self.resume_prepared_signing(now, token, prepared);
            return;
        }
        let prepared_result = prepared_result
            .and_then(|()| managed.lifecycle.unsigned())
            .and_then(|()| managed.lifecycle.permit());
        match prepared_result {
            Ok(permit) => {
                let mut request = managed.original.clone();
                request.timeout_ms =
                    Some((managed.lifecycle.deadline() - now).ceil().max(1.) as u32);
                if let Some(bearer) = managed.bearer.as_mut() {
                    match bearer
                        .read(&self.venue, &self.io.core.request_contexts)
                        .and_then(|session| {
                            session
                                .map(|session| {
                                    attach_session_headers(&mut request.headers, &[], &session)
                                })
                                .transpose()
                        }) {
                        Ok(Some(())) => {}
                        Ok(None) => {
                            self.park_bearer(now, token, request.id);
                            return;
                        }
                        Err(reason) => {
                            self.http_preparation_failed(
                                now,
                                token,
                                reason,
                                bearer_refused(reason),
                            );
                            return;
                        }
                    }
                }
                let bind = crate::engine::IoCore::http_bind(
                    token,
                    permit,
                    request,
                    managed
                        .websocket
                        .map(|_| self.io.core.websocket_write_issuer),
                );
                // Const-folded: an undeclared venue compiles the domain hold out.
                #[cfg(feature = "release-domains")]
                let bind = if V::http_release_domain().is_some() {
                    self.io.core.domain_bind(token.attempt().request, bind)
                } else {
                    Some(bind)
                };
                #[cfg(not(feature = "release-domains"))]
                let bind = Some(bind);
                if let Some(bind) = bind {
                    self.io.core.actions.push(bind);
                }
            }
            Err(Error::State) => {} // Duplicate readiness cannot replace an issued permit.
            Err(error) => self.http_preparation_failed(
                now,
                token,
                error,
                VenueError::new("HTTP preparation is no longer valid"),
            ),
        }
    }

    fn resume_prepared_signing(&mut self, now: f64, token: Preparation, prepared: Prepared) {
        let readiness = match self.io.core.prepare_http_signing(now, token, prepared) {
            Ok(readiness) => readiness,
            Err(failure) => {
                let (reason, error) = *failure;
                self.http_preparation_failed(now, token, reason, error);
                return;
            }
        };
        let (attempt, was_waiting, bearer) = match readiness {
            SigningReadiness::Waiting => return,
            SigningReadiness::Reprepare => {
                self.reprepare_http(now, token);
                return;
            }
            SigningReadiness::Ready {
                attempt,
                was_waiting,
                bearer,
            } => (attempt, was_waiting, bearer),
        };
        let request = token.attempt().request;
        // The token is read at the signed Bind; refuse before provider work.
        if let Some(bearer) = bearer {
            match bearer.current(&self.venue, &self.io.core.request_contexts) {
                Ok(revision) if bearer.wakes(revision) => {}
                Ok(_) => {
                    self.park_bearer(now, token, request);
                    return;
                }
                Err(reason) => {
                    self.http_preparation_failed(now, token, reason, bearer_refused(reason));
                    return;
                }
            }
        }
        if let Err(error) = self
            .io
            .core
            .activate_http_signing(request, attempt, was_waiting)
        {
            self.http_preparation_failed(
                now,
                token,
                error,
                VenueError::new("HTTP signing preparation failed"),
            );
        }
    }

    /// Metadata of the CURRENT prepared signing task of a managed request whose
    /// role was captured at admission. Descriptive only: it grants nothing.
    #[cfg(feature = "sign-meta")]
    pub fn sign_meta(&self, task: RequestId) -> Option<crate::sign_meta::SignMeta> {
        let prepared = self.io.core.signing.prepared_task(task);
        #[cfg(feature = "address-nonce")]
        {
            let setup = self.io.core.address_setup.current_meta(task);
            debug_assert!(prepared.is_none() || setup.is_none());
            if prepared.is_none() {
                return setup;
            }
        }
        use crate::sign_meta::{SignKind, SignMeta};
        let (request, deadline_ms) = prepared?;
        let managed = self.io.core.managed_http.get(&request)?;
        if managed.signing_attempt != Some(task) {
            return None;
        }
        let role = managed.role?;
        let context = managed.lifecycle.context();
        let slot = context.credential()?.slot;
        let kind = match context.owner() {
            Owner::Session { generation } => SignKind::Session {
                generation,
                slot,
                role,
            },
            _ => {
                let attempt = managed.lifecycle.attempt();
                SignKind::Managed {
                    request: attempt.request,
                    generation: attempt.generation,
                    slot,
                    role,
                }
            }
        };
        Some(SignMeta {
            task,
            deadline_ms,
            kind,
        })
    }

    pub(super) fn managed_sign_completed(
        &mut self,
        now: f64,
        completion: crate::signing_dispatch::Completion,
    ) {
        let mut completion = HttpSigningCompletion::new(completion);
        let permit = match self.io.core.complete_http_signing(now, &mut completion) {
            Ok(Some(ready)) => ready,
            Ok(None) => return,
            Err(failure) => {
                let (reason, error) = *failure;
                let token = completion
                    .preparation
                    .expect("a failed completion has a preparation");
                self.http_preparation_failed(now, token, reason, error);
                return;
            }
        };
        let token = completion
            .preparation
            .expect("a completed signing has a preparation");
        let Some(Action::Http(packet)) = completion.outbound.take() else {
            unreachable!("completed signing checked the packet");
        };
        let mut ready = SignedHttp {
            token,
            permit,
            packet,
            pending: completion.pending.take().expect("completed recipe"),
        };
        let request = ready.token.attempt().request;
        let managed = self
            .io
            .core
            .managed_http
            .get_mut(&request)
            .expect("completed signing retains its managed request");
        // Added after signing, so the venue signature never covers it.
        if let Some(bearer) = managed.bearer.as_mut() {
            let read = bearer
                .read(&self.venue, &self.io.core.request_contexts)
                .and_then(|session| {
                    session
                        .map(|session| {
                            attach_session_headers(
                                &mut ready.packet.headers,
                                &ready.packet.signer_headers,
                                &session,
                            )
                        })
                        .transpose()
                });
            match read {
                Ok(Some(())) => {}
                Ok(None) => {
                    // Re-signed on wake, exactly as a Stale reprepare.
                    crate::signing_dispatch::wipe(&mut Action::Http(ready.packet));
                    managed.recipe = Some(ready.pending);
                    self.park_bearer(now, ready.token, request);
                    return;
                }
                Err(reason) => {
                    crate::signing_dispatch::wipe(&mut Action::Http(ready.packet));
                    self.http_preparation_failed(now, ready.token, reason, bearer_refused(reason));
                    return;
                }
            }
        }
        if let Some(bind) = self.io.core.bind_signed_http(now, ready) {
            #[cfg(feature = "release-domains")]
            let bind = if V::http_release_domain().is_some() {
                self.io.core.domain_bind(request, bind)
            } else {
                Some(bind)
            };
            #[cfg(not(feature = "release-domains"))]
            let bind = Some(bind);
            if let Some(bind) = bind {
                self.io.core.actions.push(bind);
            }
        } else {
            #[cfg(feature = "http-mutation-barriers")]
            self.pump_mutation_group(now, request);
        }
    }

    /// A typed pre-claim failure is distinct from a response transport failure.
    /// Old preparation failures cannot remove or settle a replacement resource.
    pub fn http_preparation_failed(
        &mut self,
        now: f64,
        token: Preparation,
        reason: Error,
        mut error: VenueError,
    ) {
        self.assert_live();
        if !self
            .io
            .core
            .managed_http
            .get(&token.attempt().request)
            .is_some_and(|managed| managed.lifecycle.preparation() == token)
        {
            return;
        }
        self.io.core.dispatch_now = now;
        self.expire_read_roots(now);
        let request = token.attempt().request;
        #[cfg(feature = "http-plans")]
        if self
            .io
            .core
            .managed_http
            .get(&request)
            .is_some_and(|managed| managed.lifecycle.preparation() == token)
            && self.expire_plan_before_http_failure(now, request)
        {
            return;
        }
        let Some(managed) = self.io.core.managed_http.get(&request) else {
            return;
        };
        if managed.lifecycle.preparation() != token || managed.lifecycle.release().is_some() {
            return;
        }
        if reason == Error::Stale {
            self.reprepare_http(now, token);
            return;
        }
        let delivery = managed.delivery();
        #[cfg(not(target_arch = "wasm32"))]
        if reason == Error::TimedOut
            && !error.message.starts_with("Signing ")
            && !error.message.contains(" budget=")
        {
            error.message = format!(
                "{} ({})",
                error.message,
                managed.lifecycle.timeout_diagnostic(now)
            );
        }
        error.outcome = Some(crate::Outcome::NotSent);
        if error.kind.is_none() {
            error.kind = Some(reason.kind());
        }
        if delivery.context.operation() == Operation::Mutation {
            let _ = self.io.core.request_contexts.result(
                &delivery,
                crate::request_context::WriteResult::Failed(error.clone()),
            );
        }
        self.io
            .core
            .request_contexts
            .record_owned_read_failure(&delivery);
        self.io.core.request_contexts.enter_delivery(&delivery);
        if let Some(pending) = self.io.discard_managed(request) {
            self.begin_event_scope();
            #[cfg(not(target_arch = "wasm32"))]
            let previous_budget = std::mem::replace(
                &mut self.io.core.budget_write_delivery,
                pending.budget_write_owned,
            );
            #[cfg(feature = "http-plans")]
            {
                self.io.core.http_history_failure = None;
            }
            let previous = self.io.core.http_delivery.replace(delivery.clone());
            Cx {
                now,
                store: &mut self.store,
                io: &mut self.io,
            }
            .with_startup_delivery(pending.startup, |cx| {
                cx.io
                    .core
                    .startup_causes
                    .failed(&mut cx.io.core.startup_delivery, &error, true);
                self.venue
                    .on_http_preparation_failed(cx, pending.value, reason, error.clone());
                cx.finish_owned_read_failure(&delivery, error);
            });
            self.io.core.http_delivery = previous;
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.io.core.budget_write_delivery = previous_budget;
            }
        }
        self.io.core.request_contexts.exit_delivery(&delivery);
        #[cfg(feature = "repair-mutations")]
        self.repair_delivered(&delivery, now);
        self.finish_event_scope(now);
        self.sweep_executions(now);
        self.flush_preflight_readiness(now);
        if self.venue.cancel_needs_stored_order() {
            self.release_held(now);
        }
        #[cfg(feature = "repair-mutations")]
        self.flush_repair_notices(now);
    }

    /// Take back a mutation's release so its refusal settles like one before the claim.
    /// `None` changes nothing. Spent pacing, nonces and write revisions stay spent.
    fn withdraw_release(&mut self, request: RequestId) -> Option<Preparation> {
        let managed = self.io.core.managed_http.get_mut(&request)?;
        // A refusal before the claim ends a whole group; its siblings may have been sent.
        #[cfg(feature = "http-mutation-barriers")]
        if managed.group.is_some() {
            return None;
        }
        if managed.lifecycle.context().operation() != Operation::Mutation
            || managed.response_started
            || !managed.lifecycle.accepts_response()
        {
            return None;
        }
        self.io
            .core
            .request_contexts
            .withdraw_release(managed.lifecycle.context(), request)
            .ok()?;
        managed.lifecycle.withdraw_release();
        let preparation = managed.lifecycle.preparation();
        if let Some(pending) = self.io.pending.get_mut(&request) {
            self.venue.on_release_withdrawn(request, &mut pending.value);
        }
        Some(preparation)
    }

    /// Settle a claimed write as `notSent` on the host's proof that nothing left it. `false`
    /// changed nothing: a read, a group member or an answered write takes `Event::HttpFailed`.
    pub fn released_write_not_sent(
        &mut self,
        now: f64,
        request: RequestId,
        reason: Error,
        error: VenueError,
    ) -> bool {
        self.assert_live();
        let Some(preparation) = self.withdraw_release(request) else {
            return false;
        };
        self.http_preparation_failed(now, preparation, reason, error);
        true
    }

    /// Fail the attempts a Session retire fenced, each through the common
    /// preparation-failure path after the retiring callback has returned.
    /// Runs until the queue is empty, in place to keep the storage reserved at
    /// retire: a failure callback that retires another Session is drained here.
    /// Then re-prepare the parked calls each announce woke.
    #[cfg(feature = "session-bearer")]
    pub(super) fn flush_bearer_fences(&mut self, now: f64) {
        loop {
            if !self.io.core.bearer_fenced.is_empty() {
                let token = self.io.core.bearer_fenced.remove(0);
                self.http_preparation_failed(
                    now,
                    token,
                    Error::Revoked,
                    bearer_refused(Error::Revoked),
                );
            } else if !self.io.core.bearer_woken.is_empty() {
                let generation = self.io.core.bearer_woken.remove(0);
                self.wake_bearer_parks(now, generation);
            } else {
                return;
            }
        }
    }

    /// No Session binding exists without `session-bearer`.
    #[cfg(not(feature = "session-bearer"))]
    pub(super) fn flush_bearer_fences(&mut self, _: f64) {}

    /// Hold an unreleased call whose bundle is NotReady (or not above its
    /// `floor`) inside its own window. Its timer stays at the call deadline.
    /// A park that cannot reserve its entry fails the call NotSent.
    /// Unreachable without `session-bearer`: no call is ever bound.
    #[cfg(not(feature = "session-bearer"))]
    fn park_bearer(&mut self, _: f64, _: Preparation, _: RequestId) {}

    #[cfg(feature = "session-bearer")]
    fn park_bearer(&mut self, now: f64, token: Preparation, request: RequestId) {
        let Some(managed) = self.io.core.managed_http.get_mut(&request) else {
            return;
        };
        let Some(bearer) = managed.bearer else {
            return;
        };
        managed.waiting_route = None;
        let timer = managed.timer;
        let deadline = managed.lifecycle.deadline();
        if self
            .io
            .core
            .bearer_parked
            .iter()
            .any(|(_, parked)| *parked == request)
        {
            return;
        }
        if self.io.core.bearer_parked.try_reserve(1).is_err() {
            self.http_preparation_failed(
                now,
                token,
                Error::Capacity,
                VenueError::new("Session bearer park capacity exhausted"),
            );
            return;
        }
        self.io.core.actions.push(Action::SetTimer {
            timer,
            at_ms: deadline,
        });
        self.io
            .core
            .bearer_parked
            .push((bearer.generation(), request));
    }

    /// In park order, re-prepare the first parked call of `generation` whose
    /// current revision is above its `floor`, one at a time: each re-prepare
    /// may run venue callbacks that change the list or the revision.
    #[cfg(feature = "session-bearer")]
    fn wake_bearer_parks(&mut self, now: f64, generation: u64) {
        loop {
            let revision = self.venue.session_bearer_revision(generation);
            let next = self
                .io
                .core
                .bearer_parked
                .iter()
                .position(|(parked, request)| {
                    *parked == generation
                        && self
                            .io
                            .core
                            .managed_http
                            .get(request)
                            .and_then(|managed| managed.bearer)
                            .is_some_and(|bearer| bearer.wakes(revision))
                });
            let Some(index) = next else {
                return;
            };
            let (_, request) = self.io.core.bearer_parked.remove(index);
            let Some(token) = self
                .io
                .core
                .managed_http
                .get(&request)
                .map(|managed| managed.lifecycle.preparation())
            else {
                continue;
            };
            self.reprepare_http(now, token);
        }
    }

    /// The host checks its bound resource, calls this, and immediately invokes
    /// its transport API on Released, with no intervening await or actor hop.
    pub fn claim_http(&mut self, now: f64, mut permit: Permit) -> Result<Claim, Error> {
        self.assert_live();
        let issuer = permit.take_websocket_issuer();
        if issuer != 0 && issuer != self.io.core.websocket_write_issuer {
            return Err(Error::Revoked);
        }
        if let Some(managed) = self
            .io
            .core
            .managed_http
            .get(&permit.attempt().request)
            .filter(|managed| managed.websocket.is_some())
        {
            if !managed.lifecycle.is_current_permit(permit) {
                return Err(Error::Revoked);
            }
            let preparation = managed.lifecycle.preparation();
            self.http_preparation_failed(
                now,
                preparation,
                Error::Revoked,
                VenueError::new("WebSocket writes require a physical socket handoff"),
            );
            return Err(Error::Revoked);
        }
        self.claim_http_with_handoff(now, permit, &mut |commit| commit(&mut || true))
    }

    fn claim_http_with_handoff(
        &mut self,
        now: f64,
        permit: Permit,
        handoff: &mut crate::request_context::ClaimHandoff<'_>,
    ) -> Result<Claim, Error> {
        if !self
            .io
            .core
            .managed_http
            .get(&permit.attempt().request)
            .is_some_and(|managed| managed.lifecycle.is_current_permit(permit))
        {
            return Err(Error::Revoked);
        }
        #[cfg(feature = "http-mutation-barriers")]
        if self
            .io
            .core
            .managed_http
            .get(&permit.attempt().request)
            .is_some_and(|managed| managed.group.is_some())
        {
            return Err(Error::Revoked);
        }
        self.io.core.dispatch_now = now;
        self.expire_read_roots(now);
        let request = permit.attempt().request;
        let managed = self
            .io
            .core
            .managed_http
            .get_mut(&request)
            .ok_or(Error::Revoked)?;
        if !managed.lifecycle.is_current_permit(permit) {
            return Err(Error::Revoked);
        }
        let preparation = managed.lifecycle.preparation();
        #[cfg(any(feature = "address-nonce", feature = "nonce-handoff"))]
        if self.io.core.nonce_enabled
            && managed
                .recipe
                .as_ref()
                .is_some_and(|recipe| !recipe.nonce_identity_current(&self.io.core.identities))
        {
            self.http_preparation_failed(
                now,
                preparation,
                Error::Revoked,
                crate::signing::SignError::InvalidRequest.venue_error(),
            );
            return Err(Error::Revoked);
        }
        // Held across the veto, admission and release, so no revocation lands mid-claim.
        #[cfg_attr(target_arch = "wasm32", allow(clippy::let_unit_value))]
        let _authority = match managed.validate_send_guarded(
            &self.io.core.request_contexts,
            now,
            self.io.core.signing.provider_floor(),
        ) {
            Ok(guards) => guards,
            Err(error) => {
                self.http_preparation_failed(
                    now,
                    preparation,
                    error,
                    VenueError::new("HTTP request context is no longer active"),
                );
                return Err(error);
            }
        };
        if let Some(bearer) = managed.bearer {
            match bearer.current(&self.venue, &self.io.core.request_contexts) {
                Err(reason) => {
                    self.http_preparation_failed(now, preparation, reason, bearer_refused(reason));
                    return Err(reason);
                }
                Ok(revision) if revision.is_none() || revision != bearer.bound_revision() => {
                    // The bound bundle is gone: never bind its revision again.
                    if let Some(fenced) = self
                        .io
                        .core
                        .managed_http
                        .get_mut(&request)
                        .and_then(|managed| managed.bearer.as_mut())
                    {
                        fenced.fence();
                    }
                    self.http_preparation_failed(
                        now,
                        preparation,
                        Error::Stale,
                        VenueError::new("Session bearer revision moved"),
                    );
                    return Err(Error::Stale);
                }
                Ok(_) => {}
            }
        }
        let release_flag = self
            .io
            .core
            .request_contexts
            .release_flag(managed.lifecycle.context(), request)?;
        let pending = self.io.pending.get_mut(&request).ok_or(Error::Revoked)?;
        // Session writes change no orders: no reconciliation record and no
        // write-revision fence over unrelated command reconciliation.
        let journal = managed.lifecycle.context().operation() == Operation::Mutation
            && !matches!(managed.lifecycle.context().owner(), Owner::Session { .. });
        if journal {
            let capture = if self.io.core.streams.contains_key(&request) {
                Err(Error::Invalid)
            } else {
                self.venue.capture_http_reconciliation(&pending.value)
            }
            .and_then(|data| {
                self.io.core.http_responses.insert(
                    crate::request_context::ReconciliationRecord::new(
                        managed.lifecycle.context().owner(),
                        managed.lifecycle.context().leg(),
                        managed.lifecycle.attempt(),
                        managed.lifecycle.deadline(),
                        data,
                    ),
                    now,
                )
            });
            if let Err(error) = capture {
                self.http_preparation_failed(
                    now,
                    preparation,
                    error,
                    VenueError::new("HTTP mutation reconciliation is unavailable"),
                );
                return Err(error);
            }
        }
        let time = ReleaseTime {
            raw_ms: now,
            protocol_ms: self.io.core.protocol_clock.at(now),
            revision: self.io.core.protocol_clock.revision(),
        };
        let mut signing_release = None;
        let mut release_veto = None;
        let store = &self.store;
        let mut check_release = |venue: &V, value: &V::Pending, release: &HttpRelease| {
            venue
                .http_release_veto(store, value, release)
                .map_err(|error| {
                    release_veto = Some(error);
                    Error::Revoked
                })
        };
        #[cfg(feature = "dispatch-nonce")]
        let mut nonce_stale = false;
        #[cfg(feature = "dispatch-nonce")]
        let mut nonce_capability_failure = false;
        #[cfg(feature = "dispatch-nonce")]
        let result = if V::dispatch_nonce() && self.io.core.nonce_enabled {
            match self.http_release {
                super::HttpRelease::Mutable(admit) => managed.claim(
                    permit,
                    time,
                    &mut self.io.core.http_pacing,
                    ClaimAdmission::Mutable(&mut |release| {
                        check_release(&self.venue, &pending.value, release)?;
                        admit(&mut self.venue, &mut pending.value, release)
                    }),
                    ClaimObservation {
                        signing_release: &mut signing_release,
                        nonce_stale: &mut nonce_stale,
                    },
                    handoff,
                ),
                super::HttpRelease::NonceUnscheduled(admit) => managed.claim(
                    permit,
                    time,
                    &mut self.io.core.http_pacing,
                    ClaimAdmission::NonceUnscheduled(&mut |release| {
                        check_release(&self.venue, &pending.value, release)?;
                        admit(&self.venue, &pending.value, release)
                    }),
                    ClaimObservation {
                        signing_release: &mut signing_release,
                        nonce_stale: &mut nonce_stale,
                    },
                    handoff,
                ),
            }
        } else if managed.has_nonce_state() {
            nonce_capability_failure = true;
            Err(Error::State)
        } else {
            managed.lifecycle.claim_with_handoff(
                permit,
                time,
                &mut self.io.core.http_pacing,
                &mut |release| {
                    signing_release =
                        Some(crate::SigningRelease::new(release.signature, release.time)?);
                    match self.http_release {
                        super::HttpRelease::Mutable(admit) => {
                            check_release(&self.venue, &pending.value, release)?;
                            admit(&mut self.venue, &mut pending.value, release)
                        }
                        super::HttpRelease::NonceUnscheduled(admit) => {
                            check_release(&self.venue, &pending.value, release)?;
                            admit(&self.venue, &pending.value, release)?;
                            Ok(crate::request_context::Admission::Unscheduled)
                        }
                    }
                },
                handoff,
            )
        };
        #[cfg(not(feature = "dispatch-nonce"))]
        let result = {
            managed.lifecycle.claim_with_handoff(
                permit,
                time,
                &mut self.io.core.http_pacing,
                &mut |release| {
                    signing_release =
                        Some(crate::SigningRelease::new(release.signature, release.time)?);
                    match self.http_release {
                        super::HttpRelease::Mutable(admit) => {
                            check_release(&self.venue, &pending.value, release)?;
                            admit(&mut self.venue, &mut pending.value, release)
                        }
                        super::HttpRelease::NonceUnscheduled(admit) => {
                            check_release(&self.venue, &pending.value, release)?;
                            admit(&self.venue, &pending.value, release)?;
                            Ok(crate::request_context::Admission::Unscheduled)
                        }
                    }
                },
                handoff,
            )
        };
        if let Ok(Claim::Released(release)) = result {
            if let Some(released) = release_flag {
                *released = true;
            }
            #[cfg(feature = "http-plans")]
            self.io
                .core
                .request_contexts
                .record_read_plan_release(&managed.delivery());
            self.io
                .core
                .request_contexts
                .execution_leg_released(managed.lifecycle.context());
            managed.recipe = None;
            managed.signing_attempt = None;
            self.io
                .core
                .request_contexts
                .session_released(managed.lifecycle.context(), request);
            if journal {
                self.io.core.http_write_revision =
                    self.io.core.http_write_revision.saturating_add(1);
                let record = self
                    .io
                    .core
                    .http_responses
                    .get_mut(request)
                    .expect("reconciliation reserved before admission");
                record.release = Some(release);
                record.order_revision = self.store.orders_revision();
                record.write_revision = self.io.core.http_write_revision;
            }
            #[cfg(feature = "order-locks")]
            {
                if managed.lifecycle.context().operation() == Operation::Mutation {
                    match managed.lifecycle.context().owner() {
                        Owner::Command { id, .. } => {
                            self.io.core.order_locks.note_command_write(id)
                        }
                        // A physical Plan write is sent for every observer.
                        #[cfg(feature = "http-plans")]
                        owner @ Owner::Execution { .. } => {
                            for id in self.io.core.request_contexts.physical_observers(owner) {
                                self.io.core.order_locks.note_command_write(id);
                            }
                        }
                        #[cfg(feature = "repair-mutations")]
                        Owner::Repair { generation } => super::repair_core::repair_released(
                            &self.io.core.repairs,
                            &mut self.io.core.order_locks,
                            generation,
                            managed.lifecycle.context(),
                        ),
                        _ => {}
                    }
                }
                if managed.lifecycle.context().operation() == Operation::Read {
                    let owner = managed.lifecycle.context().owner();
                    let read = crate::order_read_cover::OrderReadMark {
                        seq: self.store.order_read_sequence(),
                        sent: now,
                        epoch: self.io.core.order_locks.token(),
                    };
                    let token = self.io.core.request_contexts.read_mark(
                        owner,
                        self.io.core.order_locks.token(),
                        read,
                    );
                    self.io.core.order_read_tokens.insert(request, token);
                }
            }
            self.venue.on_signing_release(
                SigningTarget::Http {
                    request,
                    pending: &mut pending.value,
                },
                signing_release.expect("release metadata checked before admission"),
            );
        }
        if journal && !matches!(result, Ok(Claim::Released(_))) {
            self.io.core.http_responses.remove(request);
        }
        #[cfg(feature = "dispatch-nonce")]
        if nonce_stale {
            let recipe = self
                .io
                .core
                .managed_http
                .get_mut(&request)
                .and_then(|managed| managed.recipe.as_mut())
                .expect("nonce release has a retained recipe");
            if recipe.nonce_repairs >= crate::signing_dispatch::MAX_NONCE_REPREPARES {
                self.http_preparation_failed(
                    now,
                    preparation,
                    Error::State,
                    VenueError::new("Signing nonce repair budget exhausted")
                        .kind(ErrorKind::Internal),
                );
                return Err(Error::State);
            }
            recipe.nonce_repairs += 1;
        }
        if let Err(error) = result {
            #[cfg(feature = "dispatch-nonce")]
            let message = if nonce_capability_failure {
                "HTTP nonce capability is unavailable"
            } else {
                "HTTP request was not released"
            };
            #[cfg(not(feature = "dispatch-nonce"))]
            let message = "HTTP request was not released";
            self.http_preparation_failed(
                now,
                preparation,
                error,
                release_veto.unwrap_or_else(|| VenueError::new(message)),
            );
        }
        #[cfg(feature = "release-domains")]
        if V::http_release_domain().is_some() && matches!(result, Ok(Claim::Released(_))) {
            self.io.core.domain_advance(request);
        }
        result
    }

    fn reprepare_http(&mut self, now: f64, token: Preparation) {
        if let Err(failure) = self.io.core.reprepare_http(now, token) {
            let (reason, error) = *failure;
            self.http_preparation_failed(now, token, reason, error);
        }
    }

    /// Admission metadata for a host resource or reducer. Reading it grants no
    /// permission to send and does not renew any response lease.
    pub fn http_release(&self, request: RequestId) -> Option<HttpRelease> {
        if self.failed() {
            return None;
        }
        self.io.core.managed_http.get(&request)?.lifecycle.release()
    }

    pub(super) fn expire_http_timer(&mut self, now: f64, event: &Event<'_>) -> bool {
        let Event::TimerFired { timer } = event else {
            return false;
        };
        let Some((request, managed)) = self
            .io
            .core
            .managed_http
            .iter()
            .find(|(_, managed)| managed.timer == *timer)
        else {
            return self.expire_session_wait(now, *timer);
        };
        let request = *request;
        if now.is_finite() && now < managed.lifecycle.deadline() {
            #[cfg(feature = "http-mutation-barriers")]
            if managed
                .group
                .as_ref()
                .is_some_and(|member| member.pacing_wait)
            {
                let timer = managed.timer;
                let deadline = managed.lifecycle.deadline();
                self.io
                    .core
                    .managed_http
                    .get_mut(&request)
                    .unwrap()
                    .group
                    .as_mut()
                    .unwrap()
                    .pacing_wait = false;
                self.io.core.actions.push(Action::SetTimer {
                    timer,
                    at_ms: deadline,
                });
                self.pump_mutation_group(now, request);
                return true;
            }
            if let Some(prepared) = managed.waiting_route {
                let token = managed.lifecycle.preparation();
                self.resume_prepared_signing(now, token, prepared);
                return true;
            }
            self.io.core.actions.push(Action::SetTimer {
                timer: *timer,
                at_ms: managed.lifecycle.deadline(),
            });
            return true;
        }
        #[cfg(feature = "http-plans")]
        if self.expire_plan_before_http_failure(now, request) {
            return true;
        }
        let first_action = self.io.core.actions.len();
        let managed = &self.io.core.managed_http[&request];
        let read = managed.lifecycle.context().operation() != Operation::Mutation;
        #[cfg(not(target_arch = "wasm32"))]
        let timeout_message = format!(
            "Request timed out ({})",
            managed.lifecycle.timeout_diagnostic(now)
        );
        #[cfg(not(target_arch = "wasm32"))]
        let timeout_text = timeout_message.as_str();
        #[cfg(target_arch = "wasm32")]
        let timeout_text = "Request timed out";
        if managed.lifecycle.release().is_some() {
            let kind = std::mem::replace(&mut self.io.core.http_failure_kind, ErrorKind::Timeout);
            self.handle_event_with_read_timeout(
                now,
                Event::HttpFailed {
                    request,
                    error: timeout_text,
                },
                true,
            );
            self.io.core.http_failure_kind = kind;
            self.io.discard_managed(request);
        } else {
            #[cfg(target_arch = "wasm32")]
            let timeout_message = timeout_text;
            self.http_preparation_failed(
                now,
                managed.lifecycle.preparation(),
                Error::TimedOut,
                VenueError::new(timeout_message),
            );
        }
        // Only notices from this original timeout callback receive its opaque request ID.
        // The JS host joins it to a redacted template before cancelling the resource.
        // A venue's text-only read report also gains the timeout kind, so hosts handle
        // it as a transient read failure instead of an unclassified error.
        for action in &mut self.io.core.actions[first_action..] {
            if let Action::Notice(Notice::Event(event)) = action
                && event.code == log_code::REQUEST_FAILED
            {
                if read && event.fields.iter().all(|(key, _)| *key != "kind") {
                    event
                        .fields
                        .push(("kind", ErrorKind::Timeout.as_str().into()));
                }
                event
                    .fields
                    .push(("httpTimeoutRequest", request.0.to_string().into()));
            }
        }
        true
    }

    pub(super) fn admit_http_event(&mut self, now: f64, event: &Event<'_>) -> bool {
        let request = match event {
            Event::HttpResponse { request, .. }
            | Event::HttpStart { request, .. }
            | Event::HttpChunk { request, .. }
            | Event::HttpEnd { request }
            | Event::HttpFailed { request, .. } => *request,
            _ => return true,
        };
        let Some(managed) = self.io.core.managed_http.get(&request) else {
            return true;
        };
        if !now.is_finite() || now >= managed.lifecycle.deadline() {
            let timer = managed.timer;
            self.expire_http_timer(now, &Event::TimerFired { timer });
            return false;
        }
        if !managed.lifecycle.accepts_response() {
            return false;
        }
        let started = managed.response_started;
        match event {
            Event::HttpResponse { .. } | Event::HttpStart { .. } if started => false,
            Event::HttpChunk { .. } | Event::HttpEnd { .. } if !started => false,
            Event::HttpStart { .. } => {
                self.io
                    .core
                    .managed_http
                    .get_mut(&request)
                    .expect("managed request exists")
                    .response_started = true;
                true
            }
            _ => true,
        }
    }

    pub(super) fn settle_http_event(&mut self, request: RequestId) {
        self.io.discard_managed(request);
    }

    /// Active mutations and late responses share one bounded raw collector.
    /// No mutation array is streamed into ordinary reducers before completion.
    pub(super) fn collect_write_response(
        &mut self,
        now: f64,
        event: &Event<'_>,
        admitted: bool,
    ) -> bool {
        let request = match event {
            Event::HttpResponse { request, .. }
            | Event::HttpStart { request, .. }
            | Event::HttpChunk { request, .. }
            | Event::HttpEnd { request }
            | Event::HttpFailed { request, .. } => *request,
            _ => return false,
        };
        if !self.io.core.http_responses.contains(request) {
            return false;
        }
        if !now.is_finite() {
            self.fail_write_collection(now, request, Error::Invalid);
            return true;
        }
        // Invalid duplicate/order events for an active request are ignored by
        // the ordinary admission state machine. Only retirement during timeout
        // may turn a denied current event into a valid late response.
        if !admitted && self.io.core.managed_http.contains_key(&request) {
            return true;
        }
        let collected = match event {
            Event::HttpResponse { response, .. } => self
                .io
                .core
                .http_responses
                .start(request, response.status, response.headers)
                .and_then(|()| {
                    self.io
                        .core
                        .http_responses
                        .chunk(request, response.body.as_bytes())
                }),
            Event::HttpStart {
                status, headers, ..
            } => self.io.core.http_responses.start(request, *status, headers),
            Event::HttpChunk { data, .. } => self.io.core.http_responses.chunk(request, data),
            Event::HttpEnd { .. } => Ok(()),
            Event::HttpFailed { .. } => {
                // A live request still needs the ordinary failure callback;
                // a retired failure only consumes its late-response custody.
                self.io.core.http_responses.remove(request);
                return !self.io.core.managed_http.contains_key(&request);
            }
            _ => unreachable!(),
        };
        if let Err(error) = collected {
            self.fail_write_collection(now, request, error);
            return true;
        }
        if !matches!(event, Event::HttpResponse { .. } | Event::HttpEnd { .. }) {
            return true;
        }
        let record = match self.io.core.http_responses.complete(request) {
            Ok(record) => record,
            Err(error) => {
                self.fail_write_collection(now, request, error);
                return true;
            }
        };
        let response = Response {
            status: record.status.expect("complete response has a status"),
            headers: &record.headers,
            body: std::str::from_utf8(&record.body).expect("completion validated UTF-8"),
        };
        let ordinary = !record.late;
        let proof = ResponseProof::from_status(response.status);
        if record.late {
            if proof == ResponseProof::NativeCodec {
                self.venue.reconcile_http(
                    &mut crate::request_context::Reconciliation::new(
                        &record,
                        &mut self.store,
                        self.io.core.http_write_revision,
                    ),
                    &record.data,
                    response,
                );
            }
        } else if let Some(pending) = self.io.pending.remove(&request) {
            self.begin_event_scope();
            self.count_http_status(response.status);
            #[cfg(feature = "order-locks")]
            {
                self.io.core.order_read_tokens.remove(&request);
            }
            let delivery = self
                .io
                .core
                .managed_http
                .get(&request)
                .expect("active capture has a managed request")
                .delivery();
            self.io.core.request_contexts.enter_delivery(&delivery);
            self.io
                .core
                .request_contexts
                .note_response_status(&delivery, response.status);
            #[cfg(feature = "http-plans")]
            {
                self.io.core.http_history_failure = None;
            }
            let previous = self.io.core.http_delivery.replace(delivery.clone());
            if let Some(error) = proof.error() {
                let venue = &self.venue;
                let recorded = self.io.core.request_contexts.unproven_result(
                    &delivery,
                    response.status,
                    |evidence| {
                        evidence.retry_after_ms(crate::classify::retry_after_ms(&response));
                        venue.unproven_http_evidence(&pending.value, response, evidence);
                    },
                );
                if recorded.is_ok() {
                    self.io.core.request_contexts.remember_engine_unknown(
                        &delivery,
                        Some(response.status),
                        error.cause_code,
                    );
                    self.venue.observe_unproven_http_response(
                        now,
                        self.io.core.protocol_clock.at(now),
                        &pending.value,
                        response,
                    );
                    #[cfg(feature = "http-plans")]
                    let plan = self
                        .io
                        .core
                        .request_contexts
                        .plan_from_context(&delivery.context);
                    let mut cx = Cx {
                        now,
                        store: &mut self.store,
                        io: &mut self.io,
                    };
                    let independent = if V::independent_write_plans() {
                        cx.io.core.request_contexts.independent_failure(&delivery)
                    } else {
                        None
                    };
                    if let Some(failure) = independent {
                        cx.with_independent_write_failure(failure, |cx, failure| {
                            self.venue.on_http_failed(cx, pending.value, failure)
                        });
                    } else {
                        #[cfg(feature = "http-plans")]
                        let sealed = if let Some(failure) = cx
                            .io
                            .core
                            .request_contexts
                            .independent_plan_failure(&delivery, error.clone())
                        {
                            cx.with_independent_plan_failure(
                                plan.as_ref()
                                    .expect("independent failure belongs to a Plan"),
                                failure,
                                |cx, failure| self.venue.on_http_failed(cx, pending.value, failure),
                            )
                        } else if let Some(plan) = &plan {
                            cx.fail_plan_owned(plan, error)
                        } else {
                            cx.fail_context(&delivery.context, error)
                        };
                        #[cfg(feature = "http-plans")]
                        let context_sealed = sealed.is_ok() && plan.is_none();
                        #[cfg(not(feature = "http-plans"))]
                        let context_sealed = cx.fail_context(&delivery.context, error).is_ok();
                        if context_sealed {
                            self.venue
                                .discard_unproven_http_command(delivery.context.owner());
                        }
                    }
                }
            } else {
                observe_account_auth(
                    &self.venue,
                    &pending,
                    &response,
                    true,
                    now,
                    &self.store,
                    &mut self.io.core.actions,
                );
                self.io.core.http_write_reply =
                    Some((response.status, response.headers.to_owned()));
                #[cfg(feature = "repair-mutations")]
                let previous_data = self.begin_repair_data(Some(request));
                self.venue.on_response(
                    &mut Cx {
                        now,
                        store: &mut self.store,
                        io: &mut self.io,
                    },
                    pending.value,
                    response,
                );
                #[cfg(feature = "repair-mutations")]
                self.end_repair_data(previous_data);
                self.io.core.http_write_reply = None;
            }
            self.io.core.http_delivery = previous;
            self.io.core.request_contexts.exit_delivery(&delivery);
            #[cfg(feature = "repair-mutations")]
            self.repair_delivered(&delivery, now);
            self.io.discard_managed(request);
        }
        drop(record);
        self.io.core.http_responses.remove(request);
        // Only active ordinary delivery owns event bookkeeping. Late codecs
        // never drive auth/retry/deferred commands or tickers.
        if ordinary {
            self.finish_event_scope(now);
            if self.venue.cancel_needs_stored_order() {
                self.release_held(now);
            }
        }
        true
    }

    fn fail_write_collection(&mut self, now: f64, request: RequestId, _reason: Error) {
        self.io.core.http_responses.remove(request);
        if self.io.core.managed_http.contains_key(&request) {
            // The venue answered (non-UTF-8 or oversize reply): never transport loss.
            let kind = std::mem::replace(&mut self.io.core.http_failure_kind, ErrorKind::Internal);
            self.handle_event(
                now,
                Event::HttpFailed {
                    request,
                    error: "HTTP mutation response failed integrity bounds",
                },
            );
            self.io.core.http_failure_kind = kind;
            self.io.discard_managed(request);
            if self.venue.cancel_needs_stored_order() {
                self.release_held(now);
            }
        }
    }
}

#[cfg(feature = "http-plans")]
pub(in crate::engine) struct PreparedReadCleanup {
    request: RequestId,
    preparation: Preparation,
    cancel: Action,
}

#[cfg(feature = "http-plans")]
impl<P> Io<P> {
    #[inline]
    pub(super) fn prepare_read_history_cleanup(
        &mut self,
        owner: Owner,
        leg: Option<u64>,
        notices: usize,
    ) -> Result<Vec<PreparedReadCleanup>, Error> {
        self.core_io()
            .prepare_read_history_cleanup(owner, leg, notices)
    }
    #[inline]
    pub(super) fn commit_read_history_cleanup(&mut self, cleanup: Vec<PreparedReadCleanup>) {
        self.core_io().commit_read_history_cleanup(cleanup)
    }
}

#[cfg(feature = "http-plans")]
impl crate::engine::CoreIo<'_> {
    pub(super) fn prepare_read_history_cleanup(
        &mut self,
        owner: Owner,
        leg: Option<u64>,
        notices: usize,
    ) -> Result<Vec<PreparedReadCleanup>, Error> {
        let matches = |managed: &Managed| {
            managed.lifecycle.context().owner() == owner
                && leg.is_none_or(|leg| managed.lifecycle.context().leg() == leg)
        };
        let count = self
            .core
            .managed_http
            .values()
            .filter(|managed| matches(managed))
            .count();
        let mut cleanup = Vec::new();
        cleanup
            .try_reserve_exact(count)
            .map_err(|_| Error::Capacity)?;
        // Four per request cover Cancel, its timer clear, and execution-timer clear/rearm.
        // Additional notices cover Plan timer actions, the terminal and optional marker.
        self.core
            .actions
            .try_reserve(
                count
                    .checked_mul(4)
                    .and_then(|n| n.checked_add(notices))
                    .ok_or(Error::Capacity)?,
            )
            .map_err(|_| Error::Capacity)?;
        for (request, managed) in &self.core.managed_http {
            if matches(managed) {
                cleanup.push(PreparedReadCleanup {
                    request: *request,
                    preparation: managed.lifecycle.preparation(),
                    cancel: Action::ManagedHttp(Box::new(HttpAction::Cancel {
                        preparation: managed.lifecycle.preparation(),
                        signing: managed.signing_attempt,
                    })),
                });
            }
        }
        Ok(cleanup)
    }

    pub(super) fn commit_read_history_cleanup(&mut self, cleanup: Vec<PreparedReadCleanup>) {
        for item in cleanup {
            assert!(
                self.core
                    .managed_http
                    .get(&item.request)
                    .is_some_and(|managed| managed.lifecycle.preparation() == item.preparation)
            );
            self.discard_managed_with_cancel(item.request, Some(item.cancel));
        }
    }
}

impl crate::engine::IoCore {
    // Venue hooks stay in the generic driver, after this common state transition.
    #[inline(never)]
    fn complete_http_signing(
        &mut self,
        now: f64,
        completion: &mut HttpSigningCompletion,
    ) -> Result<Option<Permit>, Box<(Error, VenueError)>> {
        #[cfg(feature = "dispatch-nonce")]
        let pending = completion.pending.as_mut().expect("unconsumed completion");
        #[cfg(not(feature = "dispatch-nonce"))]
        let pending = completion.pending.as_ref().expect("unconsumed completion");
        let Some(request) = pending.request_id() else {
            return Ok(None);
        };
        let Some(managed) = self.managed_http.get_mut(&request) else {
            if let Some(action) = completion.outbound.as_mut() {
                crate::signing_dispatch::wipe(action);
            }
            return Ok(None);
        };
        let token = managed.lifecycle.preparation();
        completion.preparation = Some(token);
        // The signature is done: its guards go with this check; the claim takes its own.
        #[cfg(not(target_arch = "wasm32"))]
        let _signed = managed.signing_authority.take();
        if let Err(reason) =
            managed.validate_send(&self.request_contexts, now, self.signing.provider_floor())
        {
            if let Some(action) = completion.outbound.as_mut() {
                crate::signing_dispatch::wipe(action);
            }
            return Err(Box::new((
                reason,
                if reason == Error::TimedOut {
                    crate::signing::SignError::TimedOut.venue_error()
                } else {
                    VenueError::new("HTTP signing result is no longer valid")
                },
            )));
        }
        if let Some(error) = completion.error {
            let reason = if error == crate::signing::SignError::TimedOut {
                Error::TimedOut
            } else {
                Error::State
            };
            return Err(Box::new((reason, error.venue_error())));
        }
        if completion.stale {
            #[cfg(feature = "dispatch-nonce")]
            if completion.nonce_stale {
                if pending.nonce_repairs >= crate::signing_dispatch::MAX_NONCE_REPREPARES {
                    return Err(Box::new((
                        Error::State,
                        VenueError::new("Signing nonce repair budget exhausted")
                            .kind(ErrorKind::Internal),
                    )));
                }
                pending.nonce_repairs += 1;
            }
            managed.recipe = completion.pending.take();
            self.reprepare_http(now, token)?;
            return Ok(None);
        }
        let prepared = pending
            .managed_freshness()
            .ok_or(Error::State)
            .and_then(|(revision, until)| {
                managed
                    .lifecycle
                    .signed(token, pending.receipt, revision, until)
            })
            .and_then(|()| managed.lifecycle.permit());
        match (prepared, completion.outbound.as_ref()) {
            (Ok(permit), Some(Action::Http(packet))) if packet.id == request => Ok(Some(permit)),
            (result, _) => {
                if let Some(action) = completion.outbound.as_mut() {
                    crate::signing_dispatch::wipe(action);
                }
                Err(Box::new((
                    result.err().unwrap_or(Error::Invalid),
                    VenueError::new("HTTP signing result is no longer valid"),
                )))
            }
        }
    }

    #[inline(never)]
    fn bind_signed_http(&mut self, now: f64, ready: SignedHttp) -> Option<Action> {
        let SignedHttp {
            token,
            permit,
            mut packet,
            pending,
        } = ready;
        let managed = self
            .managed_http
            .get_mut(&token.attempt().request)
            .expect("completed signing retains its managed request");
        packet.timeout_ms = Some(
            (managed.lifecycle.deadline().min(pending.deadline) - now)
                .ceil()
                .max(1.) as u32,
        );
        managed.recipe = Some(pending);
        #[cfg(feature = "http-mutation-barriers")]
        if let Some(member) = &mut managed.group {
            member.packet = Some(packet);
            member.permit = Some(permit);
            return None;
        }
        Some(Self::http_bind(
            token,
            permit,
            packet,
            managed.websocket.map(|_| self.websocket_write_issuer),
        ))
    }

    #[inline(never)]
    fn http_bind(
        token: Preparation,
        permit: Permit,
        packet: HttpRequest,
        websocket_issuer: Option<u64>,
    ) -> Action {
        let permit = match websocket_issuer {
            Some(issuer) => permit.with_websocket_issuer(issuer),
            None => permit,
        };
        let action = Box::new(HttpAction::Bind {
            preparation: token,
            permit,
            request: packet,
        });
        if websocket_issuer.is_some() {
            websocket_write::outbound(action)
        } else {
            Action::ManagedHttp(action)
        }
    }

    // Return refusals to the generic caller before it delivers any venue hook.
    #[inline(never)]
    fn reprepare_http(
        &mut self,
        now: f64,
        token: Preparation,
    ) -> Result<(), Box<(Error, VenueError)>> {
        let request = token.attempt().request;
        let Some(managed) = self.managed_http.get_mut(&request) else {
            return Ok(());
        };
        if managed.lifecycle.preparation() != token || managed.lifecycle.release().is_some() {
            return Ok(());
        }
        // However it leaves, a re-prepared call is no longer parked.
        #[cfg(feature = "session-bearer")]
        self.bearer_parked.retain(|(_, parked)| *parked != request);
        if let Err(error) =
            managed.validate_send(&self.request_contexts, now, self.signing.provider_floor())
        {
            return Err(Box::new((
                error,
                VenueError::new("HTTP preparation window expired"),
            )));
        }
        #[cfg(feature = "http-mutation-barriers")]
        if managed
            .group
            .as_ref()
            .is_some_and(|member| member.announced && !member.bound)
        {
            return Err(Box::new((
                Error::State,
                VenueError::new("HTTP group binding failed before claim"),
            )));
        }
        if managed.waiting_route.take().is_some() {
            self.actions.push(Action::SetTimer {
                timer: managed.timer,
                at_ms: managed.lifecycle.deadline(),
            });
        }
        // Do not advance a lifecycle generation or take its retained recipe
        // unless a fresh signing attempt can also be allocated.
        if managed.signing_attempt.is_some() && !self.signing.available_id() {
            return Err(Box::new((
                Error::Capacity,
                VenueError::new("HTTP signing identity capacity exhausted"),
            )));
        }
        let next = managed.lifecycle.reprepare();
        if let Err(error) = next {
            return Err(Box::new((
                error,
                VenueError::new("HTTP request cannot be prepared again"),
            )));
        }
        #[cfg(feature = "http-mutation-barriers")]
        if let Some(member) = &mut managed.group {
            member.reset();
        }
        let old_signing = managed.signing_attempt;
        if let Some(recipe) = managed
            .recipe
            .take()
            .or_else(|| self.signing.remove_request(request))
        {
            let next = self.signing.next_id();
            self.signing.retry(next, recipe);
            managed.signing_attempt = Some(next);
        }
        self.actions
            .push(Action::ManagedHttp(Box::new(HttpAction::Cancel {
                preparation: token,
                signing: old_signing,
            })));
        if let Some(bearer) = managed.bearer.as_mut() {
            bearer.forget_revision();
        }
        let mut http = managed.original.clone();
        http.timeout_ms = Some((managed.lifecycle.deadline() - now).ceil().max(1.) as u32);
        let action = Box::new(HttpAction::Prepare {
            #[cfg(target_arch = "wasm32")]
            request_class: managed.lifecycle.request_class() as u8,
            preparation: managed.lifecycle.preparation(),
            intent: managed.intent,
            request: http,
        });
        self.actions.push(if managed.websocket.is_some() {
            websocket_write::outbound(action)
        } else {
            Action::ManagedHttp(action)
        });
        Ok(())
    }

    /// Asks at once for every order waiting for its turn, so a stopped placement ends now rather
    /// than when its next order was due. The others wait again.
    #[inline(never)]
    pub(crate) fn wake_order_turns(&mut self, now: f64) {
        let held = (self.managed_http.values())
            .filter(|managed| managed.waiting_route.is_some())
            .map(|managed| managed.timer);
        for timer in held.chain(self.order_pace.turn.take()) {
            self.actions.push(Action::SetTimer { timer, at_ms: now });
        }
    }

    #[inline(never)]
    fn prepare_http_signing(
        &mut self,
        now: f64,
        token: Preparation,
        prepared: Prepared,
    ) -> Result<SigningReadiness, Box<(Error, VenueError)>> {
        let request = token.attempt().request;
        let Some(managed) = self.managed_http.get_mut(&request) else {
            return Ok(SigningReadiness::Waiting);
        };
        if managed.lifecycle.preparation() != token {
            return Ok(SigningReadiness::Waiting);
        }
        if let Err(error) = managed.validate(&self.request_contexts, now) {
            return Err(Box::new((
                error,
                VenueError::new("HTTP signing window expired"),
            )));
        }
        if prepared.expires_at.is_some_and(|at| now >= at) {
            return Ok(SigningReadiness::Reprepare);
        }
        let context = managed.lifecycle.context();
        let wait = match self.http_pacing.check(context.pacing(), now) {
            Ok(None) if context.operation() == Operation::Mutation => match context.owner() {
                Owner::Command { id, .. } => match self.order_pace.take_turn(id, now) {
                    crate::OrderTurn::Go => Ok(None),
                    crate::OrderTurn::Wait(ms) => Ok(Some(now + ms)),
                    crate::OrderTurn::Stop(reason) => {
                        let mut error = VenueError::new(format!(
                            "The remaining orders weren’t sent because {reason}."
                        ));
                        error.presents = true;
                        return Err(Box::new((Error::Revoked, error)));
                    }
                },
                _ => Ok(None),
            },
            wait => wait,
        };
        match wait {
            Err(error) => {
                return Err(Box::new((
                    error,
                    VenueError::new("Invalid HTTP signing pacing"),
                )));
            }
            Ok(Some(at)) => {
                managed.waiting_route = Some(prepared);
                self.actions.push(Action::SetTimer {
                    timer: managed.timer,
                    at_ms: at
                        .min(managed.lifecycle.deadline())
                        .min(prepared.expires_at.unwrap_or(f64::MAX)),
                });
                return Ok(SigningReadiness::Waiting);
            }
            Ok(None) => {}
        }
        let was_waiting = managed.waiting_route.take().is_some();
        let Some(attempt) = managed.signing_attempt else {
            return Ok(SigningReadiness::Waiting);
        };
        Ok(SigningReadiness::Ready {
            attempt,
            was_waiting,
            bearer: managed.bearer,
        })
    }

    /// Whether a managed request of `owner` is signing now. Its guards were taken from the
    /// observers present when it began, and the host may hold them apart (`take_signing_authority`).
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn signing_for(&self, owner: Owner) -> bool {
        self.managed_http.values().any(|managed| {
            managed.lifecycle.context().owner() == owner && managed.lifecycle.is_signing()
        })
    }

    #[inline(never)]
    fn activate_http_signing(
        &mut self,
        request: RequestId,
        attempt: RequestId,
        was_waiting: bool,
    ) -> Result<(), Error> {
        let managed = self
            .managed_http
            .get_mut(&request)
            .expect("signing readiness retains its managed request");
        // Held until the signature completes: no revocation lands while the provider signs.
        #[cfg(not(target_arch = "wasm32"))]
        let guards = self
            .request_contexts
            .authorize(managed.lifecycle.context().owner())?;
        managed.lifecycle.begin_signing().and_then(|_| {
            self.signing
                .activate_managed(attempt, managed.lifecycle.deadline())
                .map_err(|error| match error {
                    crate::signing::SignError::Refused => Error::Revoked,
                    _ => Error::State,
                })
        })?;
        #[cfg(not(target_arch = "wasm32"))]
        {
            managed.signing_authority = Some(guards);
        }
        if was_waiting {
            self.actions.push(Action::SetTimer {
                timer: managed.timer,
                at_ms: managed.lifecycle.deadline(),
            });
        }
        Ok(())
    }

    #[cfg(feature = "session-bearer")]
    pub(super) fn bearer_bound_mut(&mut self, generation: u64) -> Option<&mut Vec<RequestId>> {
        self.bearer_bound
            .iter_mut()
            .find(|(bound, _)| *bound == generation)
            .map(|(_, requests)| requests)
    }
}

impl crate::engine::CoreIo<'_> {
    #[cfg(feature = "http-plans")]
    /// The physical owner's live requests, listed and their cleanup actions
    /// reserved before its seal (each: clear, cancel, timer rearm), in one
    /// reservation together with `notices` further actions.
    pub(super) fn prepare_owner_retirement(
        &mut self,
        owner: Owner,
        notices: usize,
    ) -> Result<Vec<RequestId>, crate::request_context::Error> {
        let capacity = crate::request_context::Error::Capacity;
        let count = self
            .core
            .managed_http
            .values()
            .filter(|managed| managed.lifecycle.context().owner() == owner)
            .count();
        let mut requests = Vec::new();
        requests.try_reserve_exact(count).map_err(|_| capacity)?;
        requests.extend(
            self.core
                .managed_http
                .iter()
                .filter(|(_, managed)| managed.lifecycle.context().owner() == owner)
                .map(|(request, _)| *request),
        );
        let actions = count
            .checked_mul(4)
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_add(notices))
            .ok_or(capacity)?;
        self.core
            .actions
            .try_reserve(actions)
            .map_err(|_| capacity)?;
        Ok(requests)
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::request_context::{Admission, Pacing, Policy, RetryPolicy, Scope};
    mod completion {
        include!("http_completion_tests.rs");
    }
    #[cfg(feature = "http-plans")]
    include!("request_context_preflight_call_tests.rs");
    #[cfg(feature = "http-plans")]
    include!("request_context_planned_tests.rs");
    #[cfg(feature = "http-plans")]
    include!("execution_planned_tests.rs");
    #[cfg(feature = "serial-plans")]
    include!("execution_row_tests.rs");
    #[cfg(feature = "http-plans")]
    include!("request_context_reconciliation_tests.rs");
    #[cfg(feature = "http-plans")]
    include!("request_context_plan_expiry_tests.rs");
    #[cfg(feature = "http-plans")]
    include!("request_context_plan_independence_tests.rs");
    #[cfg(feature = "http-plans")]
    include!("request_context_plan_retire_tests.rs");
    #[cfg(feature = "serial-plans")]
    include!("request_context_serial_plan_tests.rs");
    #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
    include!("request_context_serial_session_tests.rs");
    #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
    include!("request_context_keyless_serial_tests.rs");
    #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
    include!("request_context_serial_call_auth_tests.rs");
    #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
    include!("request_context_session_plan_tests.rs");
    #[cfg(feature = "condition-waits")]
    include!("request_context_condition_wait_tests.rs");
    #[cfg(feature = "sign-meta")]
    include!("sign_meta_tests.rs");
    #[cfg(feature = "repair-mutations")]
    include!("repair_tests.rs");

    /// Bearer bundle attach and Bind-admission units (`session-bearer` only).
    #[cfg(feature = "session-bearer")]
    mod bearer {
        use super::*;
        use crate::request_context::SecretHeaderValue;
        use crate::request_context::SessionBearer;
        use crate::signing_headers::{MAX_HEADERS, MAX_VALUE_BYTES};

        fn session(names: &[&'static str], value: &str) -> SessionHeaders {
            SessionHeaders::new(
                names
                    .iter()
                    .map(|name| (*name, SecretHeaderValue::new(value.into()).unwrap()))
                    .collect(),
            )
            .unwrap()
        }
        fn signer(count: usize, value: &str) -> Vec<(String, String)> {
            (0..count)
                .map(|index| (format!("x-s{index}"), value.to_owned()))
                .collect()
        }
        const RECIPE_NAMES: [&str; 29] = [
            "x-r0", "x-r1", "x-r2", "x-r3", "x-r4", "x-r5", "x-r6", "x-r7", "x-r8", "x-r9",
            "x-r10", "x-r11", "x-r12", "x-r13", "x-r14", "x-r15", "x-r16", "x-r17", "x-r18",
            "x-r19", "x-r20", "x-r21", "x-r22", "x-r23", "x-r24", "x-r25", "x-r26", "x-r27",
            "x-r28",
        ];
        fn recipe(count: usize, value: &str) -> Vec<(&'static str, String)> {
            RECIPE_NAMES[..count]
                .iter()
                .map(|name| (*name, value.to_owned()))
                .collect()
        }

        /// The final packet is recipe + signer + session headers; its count limit
        /// spans all three and a refusal leaves both vectors exactly as they were.
        #[test]
        fn session_headers_count_against_the_whole_packet_including_signer_headers() {
            let signer_headers = signer(3, "v");
            let mut headers = recipe(28, "v");
            attach_session_headers(&mut headers, &signer_headers, &session(&["Cookie"], "c"))
                .expect("exactly 32 headers");
            assert_eq!(headers.len() + signer_headers.len(), MAX_HEADERS);

            let original = recipe(29, "v");
            let mut headers = original.clone();
            assert_eq!(
                attach_session_headers(&mut headers, &signer_headers, &session(&["Cookie"], "c")),
                Err(Error::Invalid)
            );
            assert_eq!(headers, original);
            assert_eq!(signer_headers, signer(3, "v"));
        }

        /// Bytes likewise: each vector fits the budget alone; together they don't.
        #[test]
        fn session_headers_byte_budget_spans_recipe_and_signer_headers() {
            let big = "x".repeat(MAX_VALUE_BYTES);
            let original = recipe(1, &big);
            let signer_headers = signer(1, &big);
            let mut headers = original.clone();
            assert_eq!(
                attach_session_headers(
                    &mut headers,
                    &signer_headers,
                    &session(&["Cookie", "X-Id"], &big)
                ),
                Err(Error::Invalid)
            );
            assert_eq!(headers, original);

            let fits = "x".repeat(MAX_VALUE_BYTES - 64);
            let mut headers = recipe(1, &fits);
            attach_session_headers(
                &mut headers,
                &signer(1, &fits),
                &session(&["Cookie", "X-Id"], &fits),
            )
            .expect("four values under the shared budget");
        }

        fn ready(revision: u64, cookie: &str) -> SessionBearer {
            SessionBearer::Ready {
                headers: session(&["Cookie"], cookie),
                revision,
            }
        }

        /// P11 (fe7lgm seed): a call seeded with `floor` = r parks on a Ready read
        /// at or below r, and binds at r+1, even when the re-login returned an
        /// identical cookie (dazzy3: the revision moves on every refresh).
        #[test]
        fn a_seeded_call_parks_until_a_revision_above_its_seed() {
            assert!(
                admit(Some(5), ready(5, "same")).is_none(),
                "Ready at the seed"
            );
            assert!(
                admit(Some(5), ready(4, "same")).is_none(),
                "Ready below the seed"
            );
            assert!(admit(Some(5), SessionBearer::NotReady).is_none());
            let (headers, revision) = admit(Some(5), ready(6, "same")).expect("newer revision");
            assert_eq!(revision, 6);
            assert_eq!(headers.entries()[0].1.expose(), "same");
            assert!(
                admit(None, ready(1, "first")).is_some(),
                "an unseeded call binds"
            );
        }
    }

    #[derive(Debug)]
    struct Pending(Context);

    include!("websocket_write_tests.rs");

    #[test]
    fn read_only_context_cannot_construct_a_websocket_write() {
        let mut engine = crate::test_support::seeded_engine(Probe::default());
        engine.start(0.);
        let mut cx = Cx {
            now: 0.,
            store: &mut engine.store,
            io: &mut engine.io,
        };
        let socket =
            cx.connect(SocketSpec::new("wss://venue.test/orders").channel(SocketChannel::Business));
        cx.io.core.actions.clear();
        let context = cx
            .http_context(
                Scope::Command(71),
                Policy {
                    operation: Operation::Read,
                    credential: None,
                    timeout_ms: 1_000,
                    pacing: None,
                    retry: RetryPolicy::Never,
                },
            )
            .unwrap();
        assert!(matches!(
            cx.websocket_write(context, socket, "order".into()),
            Err(Error::Invalid)
        ));
        assert!(cx.io.core.actions.is_empty());
    }
    #[derive(Clone, Copy, Debug)]
    enum EffectFact {
        Missing,
        Accepted,
        KnownPartial,
        PartialUnknown,
        Rejected,
        Failed,
        Overflow,
    }

    // The original control used only live issuance, not recorded-fact authority.
    fn write_effect_authority<P>(cx: &Cx<'_, P>, context: &Context) -> Result<(), Error> {
        cx.validate_http_write_effects(context)
    }
    #[derive(Default)]
    struct Probe {
        recipe_alive: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        #[cfg(feature = "session-bearer")]
        session_fixture: Option<Session>,
        #[cfg(feature = "session-bearer")]
        bearer_fixture: Option<u64>,
        count: usize,
        command: Option<CommandId>,
        deny: bool,
        store_veto: bool,
        responses: usize,
        items: usize,
        failures: Vec<(Error, Option<crate::Outcome>)>,
        failure_messages: Vec<String>,
        report_read_failure: bool,
        releases: Vec<HttpRelease>,
        receipts: usize,
        finish_in_item: Option<bool>,
        signed: bool,
        reconciliations: std::cell::RefCell<Vec<String>>,
        refuse_capture: bool,
        auth_reject: bool,
        retry_refusal: bool,
        hostile_response_patch: bool,
        command_calls: Vec<CommandId>,
        evidence_owners: std::cell::RefCell<Vec<crate::request_context::Owner>>,
        discarded_owners: Vec<crate::request_context::Owner>,
        capture_auth_details: bool,
        auth_observations: std::cell::Cell<usize>,
        hold_write_fact: Option<bool>,
        native_unproven: bool,
        effect_fact: Option<EffectFact>,
        native_effects: usize,
        housekeeping_checks: usize,
        rate_limit_header: Option<&'static str>,
        rate_pause_until: f64,
        reconciles: Vec<Option<Vec<String>>>,
        reasks: Vec<bool>,
        // The command intent a test mutation is issued under (default Place).
        mutation_intent: Option<crate::classify::Intent>,
        // A host revocation tried from inside the release veto, and whether it landed.
        #[cfg(not(target_arch = "wasm32"))]
        revoke_in_veto: Option<crate::test_support::Revocable>,
        #[cfg(not(target_arch = "wasm32"))]
        revoked_in_veto: std::cell::Cell<Option<bool>>,
        // Whether a reconcile hook ever saw borrowed delivery/read authority.
        #[cfg(feature = "order-locks")]
        reconcile_custody: bool,
        // Later reads are legs of the first read's owner (one logical read).
        legs: bool,
        // A delivered read reports itself as a complete order read.
        #[cfg(feature = "order-locks")]
        reconcile_reads: bool,
        // A delivered read commits its (empty) rows as the whole account.
        #[cfg(feature = "order-locks")]
        commit_reads: bool,
        // A FetchLeverage command tries to commit a read; whether it could.
        #[cfg(feature = "order-locks")]
        command_commits: Vec<bool>,
    }
    const GROUP: Pacing = Pacing {
        group: 1,
        minimum_gap_ms: 450.,
    };
    impl Venue for Probe {
        fn fences_command_writes() -> bool {
            true
        }
        #[cfg(feature = "session-bearer")]
        fn session_bearer_revision(&self, generation: u64) -> Option<u64> {
            self.session_fixture
                .as_ref()
                .filter(|s| s.owner() == Owner::Session { generation })
                .and(self.bearer_fixture)
        }
        #[cfg(feature = "session-bearer")]
        fn session_bearer(&self, generation: u64) -> crate::request_context::SessionBearer {
            use crate::request_context::{SecretHeaderValue, SessionBearer, SessionHeaders};
            match self.session_bearer_revision(generation) {
                Some(revision) => SessionBearer::Ready {
                    headers: SessionHeaders::authorization(
                        SecretHeaderValue::new(format!("fixture-{revision}")).unwrap(),
                    ),
                    revision,
                },
                None => SessionBearer::NotReady,
            }
        }
        #[inline]
        fn dispatch_nonce() -> bool {
            true
        }
        type Pending = Pending;
        fn observe_unproven_http_response(
            &mut self,
            now: f64,
            _: f64,
            _: &Pending,
            response: Response<'_>,
        ) {
            if response.status == 429
                && let Some(header) = self.rate_limit_header
                && let Some(seconds) = response.header(header).and_then(|v| v.parse::<f64>().ok())
            {
                self.rate_pause_until = self.rate_pause_until.max(now + seconds * 1000.);
            }
        }
        fn unproven_http_evidence(
            &self,
            pending: &Pending,
            _: Response<'_>,
            evidence: &mut crate::request_context::UnprovenEvidence,
        ) {
            self.evidence_owners.borrow_mut().push(pending.0.owner());
            if self.capture_auth_details {
                evidence.venue_code("10004");
                evidence.venue_message("authentication refused");
                assert!(evidence.order_id("native-evidence"));
            }
        }
        fn discard_unproven_http_command(&mut self, owner: crate::request_context::Owner) {
            self.discarded_owners.push(owner);
        }
        fn account_auth_outcome(
            &self,
            _: &Pending,
            _: &Response<'_>,
            _: f64,
            _: &Store,
        ) -> Option<AuthOutcome> {
            if self.native_unproven {
                self.auth_observations.set(self.auth_observations.get() + 1);
                return None;
            }
            if self.capture_auth_details {
                self.auth_observations.set(self.auth_observations.get() + 1);
                Some(AuthOutcome::Rejected)
            } else {
                None
            }
        }
        fn capture_http_reconciliation(
            &self,
            _: &Pending,
        ) -> Result<crate::request_context::ReconciliationData, Error> {
            if self.refuse_capture {
                return Err(Error::Invalid);
            }
            crate::request_context::ReconciliationData::new("native-correlation".into())
        }
        fn reconcile_http(
            &self,
            cx: &mut crate::request_context::Reconciliation<'_>,
            data: &crate::request_context::ReconciliationData,
            response: Response<'_>,
        ) {
            assert_eq!(data.as_str(), "native-correlation");
            self.reconciliations.borrow_mut().push(response.body.into());
            if response.body == "ok" {
                cx.set_order_status("one", crate::model::OrderStatus::Canceled);
                cx.set_order_status("two", crate::model::OrderStatus::Canceled);
            }
        }
        fn http_pacing(&self) -> &[Pacing] {
            &[GROUP]
        }
        fn start(&mut self, cx: &mut Cx<'_, Pending>) {
            let mut root: Option<Context> = None;
            for _ in 0..self.count {
                let scope = self.command.map_or(Scope::Background, Scope::Command);
                let policy = Policy {
                    operation: Operation::Read,
                    credential: self.signed.then(|| crate::request_context::Credential {
                        slot: CredentialSlot::Primary,
                        reference: crate::signing::KeyRef("fixture".into()),
                    }),
                    timeout_ms: 1_000,
                    pacing: Some(GROUP),
                    retry: RetryPolicy::Never,
                };
                let context = match root.as_ref().filter(|_| self.legs) {
                    Some(root) => cx.http_leg_context(root, policy),
                    None => cx.http_context(scope, policy),
                }
                .unwrap();
                root.get_or_insert_with(|| context.clone());
                let request = if self.signed {
                    cx.request_signed_managed(
                        context.clone(),
                        None,
                        Method::Post,
                        "https://venue.test/read".into(),
                        Some("{}".into()),
                        Box::new(Recipe),
                        Pending(context),
                    )
                } else {
                    cx.request_managed(
                        context.clone(),
                        None,
                        Method::Post,
                        "https://venue.test/read".into(),
                        Some("{}".into()),
                        Pending(context),
                    )
                }
                .unwrap();
                cx.stream_response(request, ArrayAt::Root);
            }
        }
        fn http_release_veto(
            &self,
            store: &Store,
            _pending: &Pending,
            _: &HttpRelease,
        ) -> Result<(), VenueError> {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(host) = &self.revoke_in_veto {
                self.revoked_in_veto.set(Some(host.revoke()));
            }
            if self.store_veto && store.order("veto").is_some() {
                return Err(VenueError::new("current Store refuses this write")
                    .kind(ErrorKind::InvalidInput)
                    .outcome(crate::Outcome::NotSent));
            }
            Ok(())
        }
        fn http_release() -> crate::HttpRelease<Self> {
            crate::HttpRelease::Mutable(|this, _, release| {
                this.releases.push(*release);
                Ok(
                    if this.deny
                        || (this.rate_limit_header.is_some()
                            && release.time.raw_ms < this.rate_pause_until)
                    {
                        Admission::Denied
                    } else {
                        Admission::Unscheduled
                    },
                )
            })
        }
        fn on_http_preparation_failed(
            &mut self,
            cx: &mut Cx<'_, Pending>,
            pending: Pending,
            reason: Error,
            error: VenueError,
        ) {
            if let Some(alive) = &self.recipe_alive {
                assert!(
                    alive.load(std::sync::atomic::Ordering::SeqCst),
                    "the completed recipe survives its failure hook"
                );
            }
            self.failures.push((reason, error.outcome));
            self.failure_messages.push(error.message.clone());
            if self.report_read_failure {
                cx.notice_error(Level::Error, log_code::REQUEST_FAILED, &error);
            }
            if pending.0.operation() == Operation::Mutation {
                cx.fail_context(&pending.0, error).unwrap();
            }
        }
        fn on_signing_receipt(
            &mut self,
            _: SigningTarget<'_, Pending>,
            _: crate::signing::SignReceipt,
        ) {
            self.receipts += 1;
        }
        fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, _: Response<'_>) {
            self.responses += 1;
            if self.native_unproven {
                cx.http_write_unproven_result(&pending.0, |evidence| {
                    evidence.venue_code("10004");
                    evidence.venue_message("invalid api signature in malformed native proof");
                    assert!(evidence.order_id("evidence-only"));
                })
                .unwrap();
                assert_eq!(
                    cx.http_write_unproven_result(&pending.0, |_| panic!("duplicate capture")),
                    Err(Error::State)
                );
                cx.fail_context(&pending.0, "invalid native ACK").unwrap();
                return;
            }
            if let Some(fact) = self.effect_fact {
                use crate::request_context::WriteResult;
                let result = match fact {
                    EffectFact::Missing => None,
                    EffectFact::Accepted => Some(WriteResult::Accepted {
                        order_ids: vec!["admitted".into()],
                    }),
                    EffectFact::KnownPartial => Some(WriteResult::KnownPartial(VenueError::new(
                        "known partial without native IDs",
                    ))),
                    EffectFact::PartialUnknown => Some(WriteResult::PartialUnknown(
                        VenueError::new("native subset with unresolved remainder"),
                    )),
                    EffectFact::Rejected => {
                        Some(WriteResult::Rejected(VenueError::new("native refused")))
                    }
                    EffectFact::Failed => Some(WriteResult::Failed(VenueError::new("unproven"))),
                    EffectFact::Overflow => Some(WriteResult::Accepted {
                        order_ids: vec!["n".repeat(1025)],
                    }),
                };
                if let Some(result) = result {
                    cx.http_write_result(&pending.0, result).unwrap();
                }
                if write_effect_authority(cx, &pending.0).is_ok() {
                    self.native_effects += 1;
                    cx.store.set_hedged(true);
                }
                if cx.validate_http_write_housekeeping(&pending.0).is_ok() {
                    self.housekeeping_checks += 1;
                }
                if matches!(fact, EffectFact::Accepted) {
                    cx.done_context(&pending.0, "ok".into()).unwrap();
                } else {
                    cx.fail_context(&pending.0, "finish native effect probe")
                        .unwrap();
                }
                return;
            }
            if self.hostile_response_patch {
                cx.store
                    .set_order_status("one", crate::model::OrderStatus::Canceled);
            }
            if pending.0.operation() == Operation::Mutation {
                #[cfg(feature = "order-locks")]
                assert!(
                    cx.io.core.order_response_token.is_none(),
                    "write cannot inherit a prior read fence"
                );
                if self.retry_refusal && self.responses == 1 {
                    use crate::classify::{CodeTable, Key, Native, NativeCode, Row, Verdict};
                    const TIMESTAMP: CodeTable = CodeTable {
                        rows: &[Row {
                            key: Key::Int(10002),
                            verdict: Verdict::RefusedResend(ErrorKind::AuthInvalid),
                            only: None,
                        }],
                        success: &[],
                        unlisted: Verdict::Unknown(None),
                        status: &[],
                    };
                    let native = Native {
                        code: NativeCode::Int(10002),
                        message: "invalid timestamp",
                    };
                    let (_, grant) = cx
                        .http_write_failure(
                            &pending.0,
                            &TIMESTAMP,
                            Some(&native),
                            "native timestamp refusal",
                            None,
                        )
                        .unwrap();
                    let context = cx.http_resend_context(&pending.0, grant.unwrap()).unwrap();
                    cx.request_signed_managed(
                        context.clone(),
                        None,
                        Method::Post,
                        "https://venue.test/write".into(),
                        Some("{}".into()),
                        Box::new(Recipe),
                        Pending(context),
                    )
                    .unwrap();
                    return;
                }
                if let Some(partial) = self.hold_write_fact {
                    let fact = if partial {
                        crate::request_context::WriteResult::KnownPartial(
                            VenueError::new("known partial").partial_ids(&["prior-native".into()]),
                        )
                    } else {
                        crate::request_context::WriteResult::Accepted {
                            order_ids: vec!["prior-native".into()],
                        }
                    };
                    cx.http_write_result(&pending.0, fact).unwrap();
                    return;
                }
                if self.auth_reject {
                    let error = VenueError::new("native authentication refusal")
                        .kind(ErrorKind::AuthInvalid);
                    cx.http_write_result(
                        &pending.0,
                        crate::request_context::WriteResult::Rejected(error.clone()),
                    )
                    .unwrap();
                    cx.fail_context(&pending.0, error).unwrap();
                    return;
                }
                cx.http_write_result(
                    &pending.0,
                    crate::request_context::WriteResult::Accepted { order_ids: vec![] },
                )
                .unwrap();
                cx.done_context(&pending.0, "ok".into()).unwrap();
            } else {
                #[cfg(feature = "order-locks")]
                if self.reconcile_reads {
                    cx.orders_reconciled(None);
                }
                #[cfg(feature = "order-locks")]
                if self.commit_reads {
                    cx.commit_orders_read(
                        crate::order_read_cover::OrderReadScope::Account {
                            key: "all",
                            account: &["all"],
                        },
                        |_| true,
                        Vec::new(),
                        &[],
                    );
                }
                cx.finish_http_context(&pending.0).unwrap();
            }
        }
        fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, _: &str) {
            self.items += 1;
            if let Some(fail) = self.finish_in_item {
                if fail {
                    cx.fail_context(&pending.0, "stopped during streaming")
                        .unwrap();
                } else {
                    cx.done_context(&pending.0, "null".into()).unwrap();
                }
            }
        }
        fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
            if self.report_read_failure {
                cx.notice(Level::Error, log_code::REQUEST_FAILED, error);
                return;
            }
            if pending.0.operation() == Operation::Mutation {
                cx.fail_context(&pending.0, error).unwrap();
            } else {
                panic!("unexpected transport failure");
            }
        }
        fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, symbols: Option<&[String]>) {
            self.reconciles.push(symbols.map(<[String]>::to_vec));
            self.reasks.push(cx.reconcile_reask());
            #[cfg(feature = "order-locks")]
            {
                self.reconcile_custody |= _cx_has_custody(cx);
            }
        }
        fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
            if let Command::FetchLeverage { command, .. }
            | Command::CancelSymbolOrders { command, .. } = &command
            {
                self.command_calls.push(*command);
            }
            if let Command::FetchLeverage { command, .. } = command {
                #[cfg(feature = "order-locks")]
                self.command_commits.push(
                    cx.commit_orders_read(
                        crate::order_read_cover::OrderReadScope::Account {
                            key: "all",
                            account: &["all"],
                        },
                        |_| true,
                        Vec::new(),
                        &[],
                    )
                    .is_some(),
                );
                cx.done(command, "null".into());
            }
        }
        fn on_open(&mut self, _: &mut Cx<'_, Pending>, _: SocketId) {}
        fn on_message(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: &str) {}
        fn on_close(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: u16) {}
        fn on_timer(&mut self, _: &mut Cx<'_, Pending>, _: TimerId) {
            panic!("engine timer leaked to venue");
        }
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    struct Recipe;
    impl crate::SignStep for Recipe {
        fn prepare(
            &mut self,
            outbound: &mut Action,
            context: &crate::DispatchContext<'_>,
        ) -> Result<crate::signing::SignRequest, crate::signing::SignError> {
            let Action::Http(http) = outbound else {
                return Err(crate::signing::SignError::InvalidRequest);
            };
            http.url = format!("https://venue.test/read?stamp={}", context.stamp_ms());
            Ok(crate::signing::SignRequest {
                receipt: crate::signing::SignReceipt {
                    nonce: None,
                    stamp_ms: Some(context.stamp_ms()),
                    expiry_ms: Some(context.stamp_ms() + 3_000.),
                },
                context: Default::default(),
                operations: vec![crate::signing::Operation::Present {
                    key: crate::signing::KeyRef("fixture".into()),
                }],
            })
        }
        fn apply(
            &mut self,
            outbound: &mut Action,
            result: &crate::signing::SignResult,
        ) -> Result<(), crate::signing::SignError> {
            let Action::Http(http) = outbound else {
                return Err(crate::signing::SignError::InvalidRequest);
            };
            http.signer_headers.push((
                "x-credential".into(),
                String::from_utf8(result.values[0].clone())
                    .map_err(|_| crate::signing::SignError::InvalidResult)?,
            ));
            Ok(())
        }
        fn freshness_ms(&self) -> f64 {
            3_000.
        }
    }

    fn route(engine: &mut Engine<Probe>, token: Preparation, at: f64) -> Vec<Action> {
        engine.http_prepared(
            at,
            token,
            Prepared {
                id: token.attempt().request.0,
                expires_at: None,
            },
        );
        engine.drain_actions().collect()
    }
    fn work(actions: &[Action]) -> (RequestId, crate::signing::SignRequest) {
        actions
            .iter()
            .find_map(|action| match action {
                Action::Sign { attempt, work, .. } => Some((*attempt, work.clone())),
                _ => None,
            })
            .expect("signing work after route readiness")
    }
    fn signed(
        engine: &mut Engine<Probe>,
        at: f64,
        attempt: RequestId,
        work: crate::signing::SignRequest,
    ) -> Vec<Action> {
        engine.handle(
            at,
            Event::Signed {
                attempt,
                result: Ok(crate::signing::SignResult {
                    values: vec![b"value".to_vec()],
                    receipt: work.receipt,
                    headers: vec![],
                }),
            },
        );
        engine.drain_actions().collect()
    }
    fn bound(actions: &[Action]) -> Permit {
        actions
            .iter()
            .find_map(|action| match action {
                Action::ManagedHttp(action) => match action.as_ref() {
                    HttpAction::Bind {
                        permit, request, ..
                    } => {
                        assert_eq!(
                            request.signer_headers,
                            [("x-credential".into(), "value".into())]
                        );
                        Some(*permit)
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("bound signed packet")
    }

    struct WsRecipe;
    impl crate::SignStep for WsRecipe {
        fn prepare(
            &mut self,
            _: &mut Action,
            _: &crate::DispatchContext<'_>,
        ) -> Result<crate::signing::SignRequest, crate::signing::SignError> {
            Ok(crate::signing::SignRequest {
                receipt: Default::default(),
                context: Default::default(),
                operations: vec![crate::signing::Operation::Present {
                    key: crate::signing::KeyRef("fixture".into()),
                }],
            })
        }
        fn apply(
            &mut self,
            outbound: &mut Action,
            _: &crate::signing::SignResult,
        ) -> Result<(), crate::signing::SignError> {
            let Action::WsSend { text, .. } = outbound else {
                return Err(crate::signing::SignError::InvalidRequest);
            };
            *text = "signed auth".into();
            Ok(())
        }
        fn freshness_ms(&self) -> f64 {
            3_000.
        }
    }

    #[test]
    fn managed_prepare_carries_the_issued_public_egress_route_through_repreparation() {
        use crate::request_context::{Egress, RoutingIntent};
        for (egress, route) in [
            (Egress::PublicCors, crate::RequestRoute::PublicCors),
            (Egress::Direct, crate::RequestRoute::Direct),
        ] {
            let (mut engine, _) = start(Probe::default());
            engine.drain_actions().for_each(drop);
            let mut cx = Cx {
                now: 0.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            let context = cx
                .http_context_with_egress(
                    Scope::Background,
                    Policy {
                        operation: Operation::Read,
                        credential: None,
                        timeout_ms: 1_000,
                        pacing: None,
                        retry: RetryPolicy::Never,
                    },
                    egress,
                )
                .unwrap();
            cx.request_managed(
                context.clone(),
                None,
                Method::Post,
                "https://venue.test/candles".into(),
                None,
                Pending(context),
            )
            .unwrap();
            let prepared = |engine: &mut Engine<Probe>| {
                engine
                    .drain_actions()
                    .find_map(|a| match a {
                        Action::ManagedHttp(a) => match *a {
                            HttpAction::Prepare {
                                preparation,
                                intent,
                                request,
                            } => Some((preparation, intent, request.route)),
                            _ => None,
                        },
                        _ => None,
                    })
                    .unwrap()
            };
            let (first, intent, declared) = prepared(&mut engine);
            assert_eq!((intent, declared), (RoutingIntent::Public, Some(route)));
            // A stale route re-prepares the same original packet, route included.
            bind(&mut engine, first, 0.5);
            engine.http_preparation_failed(1., first, Error::Stale, VenueError::new("expired"));
            let (second, intent, declared) = prepared(&mut engine);
            assert_ne!(second, first);
            assert_eq!((intent, declared), (RoutingIntent::Public, Some(route)));
        }
    }

    #[test]
    fn managed_http_keeps_signed_ws_and_plain_subscription_barriers_with_cancellation() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            signed: true,
            ..Probe::default()
        });
        let socket = SocketId(99);
        {
            let mut cx = Cx {
                now: 0.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            cx.send_signed(
                socket,
                ControlFrame::authentication("auth"),
                Box::new(WsRecipe),
            );
            cx.send(socket, ControlFrame::subscription("subscription"));
            let context = cx
                .http_context(
                    Scope::Background,
                    Policy {
                        operation: Operation::Read,
                        credential: Some(crate::request_context::Credential {
                            slot: CredentialSlot::Primary,
                            reference: crate::signing::KeyRef("fixture".into()),
                        }),
                        timeout_ms: 1_000,
                        pacing: Some(GROUP),
                        retry: RetryPolicy::Never,
                    },
                )
                .unwrap();
            cx.request_signed_managed(
                context.clone(),
                None,
                Method::Post,
                "https://venue.test/read".into(),
                None,
                Box::new(Recipe),
                Pending(context),
            )
            .unwrap();
        }
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(
            actions
                .iter()
                .all(|a| !matches!(a, Action::Sign { .. } | Action::WsSend { .. }))
        );
        let third = actions
            .iter()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match a.as_ref() {
                    HttpAction::Prepare { preparation, .. } => Some(*preparation),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        // C is ready, but cannot cross signed WS + subscription sequence.
        assert!(route(&mut engine, third, 1.).is_empty());
        let (second, input) = work(&route(&mut engine, tokens[1], 2.));
        let actions = signed(&mut engine, 3., second, input);
        bound(&actions);
        assert!(
            actions
                .iter()
                .all(|a| !matches!(a, Action::Sign { .. } | Action::WsSend { .. }))
        );
        let (first, _) = work(&route(&mut engine, tokens[0], 4.));
        let context = engine
            .io
            .pending
            .get(&tokens[0].attempt().request)
            .unwrap()
            .value
            .0
            .clone();
        {
            let mut cx = Cx {
                now: 5.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            cx.finish_http_context(&context).unwrap();
        }
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(actions.iter().any(|a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Cancel { signing: Some(id), .. } if *id == first))));
        let (ws, input) = work(&actions);
        assert_ne!(ws, second);
        assert_ne!(ws, first);
        let actions = signed(&mut engine, 6., ws, input);
        let auth = actions
            .iter()
            .position(|a| matches!(a, Action::WsSend { text, .. } if text == "signed auth"))
            .unwrap();
        let subscription = actions
            .iter()
            .position(|a| matches!(a, Action::WsSend { text, .. } if text == "subscription"))
            .unwrap();
        let after = actions
            .iter()
            .position(|a| matches!(a, Action::Sign { .. }))
            .unwrap();
        assert!(auth < subscription && subscription < after);
        // Ready B keeps only its original unsigned recipe, never presented bytes.
        let b = engine
            .io
            .core
            .managed_http
            .get(&tokens[1].attempt().request)
            .unwrap();
        assert!(b.original.signer_headers.is_empty());
        let Action::Http(unsigned) = &b.recipe.as_ref().unwrap().outbound else {
            panic!("HTTP recipe");
        };
        assert!(unsigned.signer_headers.is_empty());
        assert!(!unsigned.url.contains("stamp="));
    }

    #[test]
    fn invalid_recipe_and_full_signing_queue_preserve_continuation_without_resources() {
        struct Invalid;
        impl crate::SignStep for Invalid {
            fn prepare(
                &mut self,
                _: &mut Action,
                _: &crate::DispatchContext<'_>,
            ) -> Result<crate::signing::SignRequest, crate::signing::SignError> {
                panic!("invalid recipe must fail before preparation");
            }
            fn apply(
                &mut self,
                _: &mut Action,
                _: &crate::signing::SignResult,
            ) -> Result<(), crate::signing::SignError> {
                panic!("invalid recipe");
            }
            fn freshness_ms(&self) -> f64 {
                f64::NAN
            }
        }
        for full in [false, true] {
            let mut engine = crate::test_support::seeded_engine(Probe::default());
            if full {
                for n in 0..256 {
                    let id = engine.io.core.signing.next_id();
                    engine
                        .io
                        .core
                        .signing
                        .stage(
                            id,
                            Action::Http(HttpRequest {
                                id: RequestId(10_000 + n),
                                method: Method::Get,
                                route: None,
                                timeout_ms: None,
                                url: "https://venue.test/read".into(),
                                headers: vec![],
                                signer_headers: vec![],
                                body: None,
                            }),
                            Box::new(Recipe),
                            TimerId(0),
                            0.,
                        )
                        .unwrap();
                }
            }
            let mut cx = Cx {
                now: 0.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            let context = cx
                .http_context(
                    Scope::Background,
                    Policy {
                        operation: Operation::Read,
                        credential: Some(crate::request_context::Credential {
                            slot: CredentialSlot::Primary,
                            reference: crate::signing::KeyRef("fixture".into()),
                        }),
                        timeout_ms: 1_000,
                        pacing: Some(GROUP),
                        retry: RetryPolicy::Never,
                    },
                )
                .unwrap();
            let step: Box<dyn crate::SignStep> = if full {
                Box::new(Recipe)
            } else {
                Box::new(Invalid)
            };
            let result = cx.request_signed_managed(
                context.clone(),
                None,
                Method::Get,
                "https://venue.test/read".into(),
                None,
                step,
                Pending(context.clone()),
            );
            let expected = if full {
                Error::Capacity
            } else {
                Error::Invalid
            };
            assert!(
                matches!(result, Err((Pending(returned), error)) if error == expected && returned == context)
            );
            assert!(cx.io.pending.is_empty());
            assert!(cx.io.core.managed_http.is_empty());
            assert!(cx.io.core.timers.is_empty());
            assert!(cx.io.core.actions.is_empty());
        }
    }

    // These controls exercise downstream narrower-window custody only. Initial
    // queue resource/packet capture is verified by owned admission separately.
    fn narrow_physical_window(engine: &mut Engine<Probe>, token: Preparation, deadline: f64) {
        let managed = engine
            .io
            .core
            .managed_http
            .get_mut(&token.attempt().request)
            .unwrap();
        assert!(deadline < managed.lifecycle.deadline());
        managed.lifecycle.narrow_test_window(0., deadline);
        assert_eq!(managed.lifecycle.preparation(), token);
    }

    #[test]
    fn physical_window_unsigned_bind_uses_remaining_cap_and_retains_payload() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            ..Probe::default()
        });
        let token = tokens[0];
        narrow_physical_window(&mut engine, token, 50.);
        let actions = route(&mut engine, token, 10.);
        assert!(actions.iter().any(|a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Bind { request, .. } if request.timeout_ms == Some(40) && request.url == "https://venue.test/read" && request.body.as_deref() == Some("{}")))));
    }

    /// The Bind packet's Bearer copy is wiped with the packet: on a signed
    /// refusal, and for any action the host never drained when the engine drops.
    #[cfg(feature = "session-bearer")]
    #[test]
    fn bind_wipe_zeroizes_the_bearer_copy() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            ..Probe::default()
        });
        let mut bind = route(&mut engine, tokens[0], 10.)
            .into_iter()
            .find(|a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Bind { .. })))
            .expect("bind");
        let Action::ManagedHttp(managed) = &mut bind else {
            unreachable!()
        };
        let HttpAction::Bind { request, .. } = managed.as_mut() else {
            unreachable!()
        };
        request
            .headers
            .insert(0, ("Authorization", "Bearer jwt-secret".into()));
        crate::signing_dispatch::wipe(&mut bind);
        let Action::ManagedHttp(managed) = &bind else {
            unreachable!()
        };
        let HttpAction::Bind { request, .. } = managed.as_ref() else {
            unreachable!()
        };
        assert!(request.headers.iter().all(|(_, value)| value.is_empty()));
        assert!(request.url.is_empty());
    }

    #[test]
    fn physical_window_default_timeout_keeps_existing_signing_diagnostic() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let token = tokens[0];
        let (attempt, input) = work(&route(&mut engine, token, 10.));
        let actions = signed(&mut engine, 1_000., attempt, input);
        assert!(!actions.iter().any(
            |a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Bind { .. }))
        ));
        assert_eq!(
            engine.venue.failure_messages,
            ["Signing timed out before dispatch"]
        );
        assert_eq!(
            engine.venue.failures,
            [(Error::TimedOut, Some(crate::Outcome::NotSent))]
        );
    }

    #[test]
    fn physical_window_refuses_route_preparation_at_exact_expiry() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let token = tokens[0];
        narrow_physical_window(&mut engine, token, 50.);
        let actions = route(&mut engine, token, 50.);
        assert!(!actions.iter().any(|a| matches!(a, Action::Sign { .. })));
        assert_eq!(engine.venue.receipts, 0);
        assert_eq!(
            engine.venue.failures,
            [(Error::TimedOut, Some(crate::Outcome::NotSent))]
        );
    }

    #[test]
    fn physical_window_delayed_drain_never_prepares_provider_work_after_cap() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let token = tokens[0];
        narrow_physical_window(&mut engine, token, 50.);
        engine.http_prepared(
            49.,
            token,
            Prepared {
                id: 7,
                expires_at: None,
            },
        );
        engine.prepare_dispatch(50.);
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(!actions.iter().any(|a| matches!(a, Action::Sign { .. })));
        assert_eq!(engine.venue.receipts, 0);
        assert_eq!(
            engine.venue.failures,
            [(Error::TimedOut, Some(crate::Outcome::NotSent))]
        );
    }

    #[test]
    fn physical_window_timeout_adjustment_cannot_renew_activated_provider_work() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let token = tokens[0];
        narrow_physical_window(&mut engine, token, 50.);
        engine.http_prepared(
            49.,
            token,
            Prepared {
                id: 7,
                expires_at: None,
            },
        );
        Cx {
            now: 49.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .request_timeout(token.attempt().request, 1_000);
        engine.prepare_dispatch(50.);
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(!actions.iter().any(|a| matches!(a, Action::Sign { .. })));
        assert_eq!(engine.venue.receipts, 0);
        assert_eq!(
            engine.venue.failures,
            [(Error::TimedOut, Some(crate::Outcome::NotSent))]
        );
    }

    #[test]
    fn physical_window_tighter_timeout_survives_signed_bind() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let token = tokens[0];
        narrow_physical_window(&mut engine, token, 50.);
        Cx {
            now: 0.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .request_timeout(token.attempt().request, 20);
        let actions = route(&mut engine, token, 1.);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Sign { timeout_ms: 19, .. }))
        );
        let (attempt, input) = work(&actions);
        let actions = signed(&mut engine, 10., attempt, input);
        bound(&actions);
        assert!(actions.iter().any(|a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Bind { request, .. } if request.timeout_ms == Some(10) && request.url == "https://venue.test/read?stamp=1" && request.body.as_deref() == Some("{}")))));
    }

    #[test]
    fn physical_window_caps_sign_and_bind_timeouts_without_changing_signed_payload() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let token = tokens[0];
        narrow_physical_window(&mut engine, token, 50.);
        let actions = route(&mut engine, token, 10.);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Sign { timeout_ms: 40, .. }))
        );
        let (attempt, input) = work(&actions);
        let actions = signed(&mut engine, 30., attempt, input);
        bound(&actions);
        assert!(actions.iter().any(|a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Bind { request, .. } if request.timeout_ms == Some(20) && request.url == "https://venue.test/read?stamp=10" && request.body.as_deref() == Some("{}")))));
    }

    #[test]
    fn physical_window_retires_parked_provider_at_exact_cap_without_bind() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let token = tokens[0];
        narrow_physical_window(&mut engine, token, 50.);
        let (attempt, input) = work(&route(&mut engine, token, 10.));
        let actions = signed(&mut engine, 50., attempt, input);
        assert!(!actions.iter().any(
            |a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Bind { .. }))
        ));
        assert_eq!(
            engine.venue.failures,
            [(Error::TimedOut, Some(crate::Outcome::NotSent))]
        );
        assert!(engine.io.core.managed_http.is_empty());
    }

    #[test]
    fn physical_window_expiry_precedes_provider_refusal_and_stale_revision() {
        for stale in [false, true] {
            let (mut engine, tokens) = start(Probe {
                count: 1,
                signed: true,
                ..Probe::default()
            });
            let token = tokens[0];
            narrow_physical_window(&mut engine, token, 50.);
            let (attempt, _) = work(&route(&mut engine, token, 10.));
            if stale {
                assert!(engine.io.core.protocol_clock.observe(20., 520.));
            }
            engine.handle(
                50.,
                Event::Signed {
                    attempt,
                    result: Err(crate::signing::SignError::Refused),
                },
            );
            let actions = engine.drain_actions().collect::<Vec<_>>();
            assert_eq!(
                engine.venue.failures,
                [(Error::TimedOut, Some(crate::Outcome::NotSent))]
            );
            assert_eq!(
                engine.venue.failure_messages,
                ["Signing timed out before dispatch"]
            );
            assert!(!actions.iter().any(|a| matches!(a, Action::Sign { .. }) || matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Prepare { .. } | HttpAction::Bind { .. }))));
            assert_eq!(engine.venue.releases.len(), 0);
        }
    }

    #[test]
    fn physical_window_expiry_precedes_reprepare_identity_capacity() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let token = tokens[0];
        narrow_physical_window(&mut engine, token, 50.);
        let (attempt, input) = work(&route(&mut engine, token, 10.));
        bound(&signed(&mut engine, 11., attempt, input));
        engine
            .io
            .core
            .signing
            .set_test_ids(crate::resource_ids::ResourceIds::starting_at(
                crate::resource_ids::MAX_RESOURCE_ID + 1,
            ));
        assert!(!engine.io.core.signing.available_id());
        assert!(!engine.failed());
        engine.reprepare_http(50., token);
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert_eq!(
            engine.venue.failures,
            [(Error::TimedOut, Some(crate::Outcome::NotSent))]
        );
        assert!(!actions.iter().any(|a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Prepare { .. } | HttpAction::Bind { .. }))));
        assert!(!engine.failed());
    }

    #[test]
    fn physical_window_reprepare_retains_cap_and_early_timer_rearms_to_it() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let old = tokens[0];
        narrow_physical_window(&mut engine, old, 500.);
        let timer = engine.io.core.managed_http[&old.attempt().request].timer;
        let (attempt, input) = work(&route(&mut engine, old, 10.));
        let permit = bound(&signed(&mut engine, 11., attempt, input));
        assert!(engine.io.core.protocol_clock.observe(12., 512.));
        assert_eq!(engine.claim_http(12., permit), Err(Error::Stale));
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(actions.iter().any(|a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Prepare { request, preparation, .. } if request.timeout_ms == Some(488) && *preparation != old))));
        engine.handle(20., Event::TimerFired { timer });
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::SetTimer { timer: id, at_ms: 500. } if *id == timer))
        );
        assert!(engine.venue.failures.is_empty());
    }

    #[test]
    fn physical_window_write_ack_at_cap_is_unknown_before_ordinary_codec() {
        for split in [false, true] {
            for at in [49., 50.] {
                let mut engine = crate::test_support::seeded_engine(Probe::default());
                let (_, token, timer) = mutation(&mut engine, 610, 0.);
                narrow_physical_window(&mut engine, token, 50.);
                let request = token.attempt().request;
                let permit = bind(&mut engine, token, 1.);
                assert!(matches!(
                    engine.claim_http(1., permit),
                    Ok(Claim::Released(_))
                ));
                assert!(engine.io.managed_response_live(request, token, 49.));
                assert!(!engine.io.managed_response_live(request, token, 50.));
                engine.drain_actions().for_each(drop);
                if split {
                    engine.handle(
                        10.,
                        Event::HttpStart {
                            request,
                            status: 200,
                            headers: "",
                        },
                    );
                    engine.handle(
                        11.,
                        Event::HttpChunk {
                            request,
                            data: b"o",
                        },
                    );
                    assert_eq!(engine.venue.responses, 0);
                }
                engine.handle(25., Event::TimerFired { timer });
                let actions = engine.drain_actions().collect::<Vec<_>>();
                assert!(actions.iter().any(
                    |a| matches!(a, Action::SetTimer { timer: id, at_ms: 50. } if *id == timer)
                ));
                if split {
                    engine.handle(
                        at,
                        Event::HttpChunk {
                            request,
                            data: b"k",
                        },
                    );
                    assert_eq!(engine.venue.responses, 0);
                    engine.handle(at, Event::HttpEnd { request });
                } else {
                    engine.handle(
                        at,
                        Event::HttpResponse {
                            request,
                            response: Response {
                                status: 200,
                                headers: "",
                                body: "ok",
                            },
                        },
                    );
                }
                let actions = engine.drain_actions().collect::<Vec<_>>();
                if at < 50. {
                    assert_eq!(engine.venue.responses, 1);
                    assert!(actions.iter().any(|a| matches!(
                        a,
                        Action::Notice(Notice::CommandDone { command: 610, .. })
                    )));
                } else {
                    assert_eq!(engine.venue.responses, 0);
                    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 610, error }) if error.outcome == Some(crate::Outcome::Unknown))));
                    assert_eq!(engine.venue.reconciliations.borrow().as_slice(), &["ok"]);
                }
            }
        }
    }

    #[test]
    fn signed_reads_wait_for_routes_and_parked_provider_does_not_block_independent_ready_http() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            signed: true,
            ..Probe::default()
        });
        assert!(engine.io.core.signing.next_work().is_none());
        // Later route/provider can complete first; neither consumes admission.
        let (second, second_work) = work(&route(&mut engine, tokens[1], 100.));
        let (first, first_work) = work(&route(&mut engine, tokens[0], 101.));
        assert_eq!(first_work.receipt.stamp_ms, Some(101.));
        let second_packet = signed(&mut engine, 700., second, second_work);
        let second_permit = bound(&second_packet);
        assert_eq!(engine.venue().receipts, 0);
        assert!(matches!(
            engine.claim_http(700., second_permit),
            Ok(Claim::Released(_))
        ));
        assert_eq!(engine.venue().receipts, 1);
        response(&mut engine, tokens[1], 700.);
        let first_packet = signed(&mut engine, 701., first, first_work);
        let first_permit = bound(&first_packet);
        assert_eq!(engine.claim_http(701., first_permit), Err(Error::TimedOut));
        // The original 1000ms bound wins over a 1150ms pacing wake.
        assert_eq!(engine.venue().releases.len(), 1);
        assert_eq!(
            engine.venue().failures,
            [(Error::TimedOut, Some(crate::Outcome::NotSent))]
        );
    }

    #[test]
    fn calibration_change_reprepares_with_new_provider_id_and_same_original_deadline() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let old = tokens[0];
        let (attempt, input) = work(&route(&mut engine, old, 100.));
        let permit = bound(&signed(&mut engine, 101., attempt, input.clone()));
        assert!(engine.io.core.protocol_clock.observe(102., 602.));
        assert_eq!(engine.claim_http(102., permit), Err(Error::Stale));
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(actions.iter().any(|a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Cancel { preparation, signing: Some(id) } if *preparation == old && *id == attempt))));
        let next = actions
            .iter()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match a.as_ref() {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } => {
                        assert_eq!(request.timeout_ms, Some(898));
                        Some(*preparation)
                    }
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        assert_ne!(old, next);
        assert!(signed(&mut engine, 103., attempt, input).iter().all(|a| !matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Bind { .. }))));
        let (new_attempt, input) = work(&route(&mut engine, next, 104.));
        assert_ne!(new_attempt, attempt);
        assert_eq!(input.receipt.stamp_ms, Some(604.));
        let permit = bound(&signed(&mut engine, 105., new_attempt, input));
        let Ok(Claim::Released(release)) = engine.claim_http(106., permit) else {
            panic!("fresh release");
        };
        assert_eq!(release.time.raw_ms, 106.);
        assert_eq!(release.time.protocol_ms, 606.);
        assert_eq!(release.signature.stamp_ms, Some(604.));
        assert_eq!(release.signature_valid_until, Some(1000.));
        assert_eq!(engine.venue().receipts, 1);
    }

    #[test]
    fn unsolicited_provider_failure_before_route_preparation_cannot_retire_a_managed_read() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let attempt = engine
            .io
            .core
            .managed_http
            .get(&tokens[0].attempt().request)
            .unwrap()
            .signing_attempt
            .unwrap();
        assert!(!engine.signing_pending(attempt));
        engine.handle(
            1.,
            Event::Signed {
                attempt,
                result: Err(crate::signing::SignError::Refused),
            },
        );
        assert!(engine.http_preparation_pending(tokens[0]));
        assert!(engine.venue().failures.is_empty());
        let (id, input) = work(&route(&mut engine, tokens[0], 2.));
        assert_eq!(id, attempt);
        assert!(engine.signing_pending(id));
        let permit = bound(&signed(&mut engine, 3., id, input));
        assert!(!engine.signing_pending(id));
        assert!(matches!(
            engine.claim_http(4., permit),
            Ok(Claim::Released(_))
        ));
    }

    /// TEAL-872 (Codex r1 1, 2): a send holds the host's authority from signing activation until
    /// the signature completes, and across the whole claim (veto, admission, release), so a
    /// revocation then refuses instead of landing between check and use. Revoked while nothing
    /// is held, the request is refused `notSent` before anything leaves.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_command_authority_is_held_across_each_commitment() {
        use crate::test_support::Revocable;
        for stage in ["sign", "claim", "release"] {
            let host = Revocable::default();
            let (mut engine, tokens) = start_with(
                Probe {
                    count: 1,
                    signed: true,
                    command: Some(7),
                    revoke_in_veto: (stage == "release").then(|| host.clone()),
                    ..Probe::default()
                },
                |engine| assert!(engine.set_command_authority(0., 7, host.authority())),
            );
            if stage == "sign" {
                assert!(host.revoke());
            }
            let routed = route(&mut engine, tokens[0], 10.);
            let signing = routed.iter().find_map(|action| match action {
                Action::Sign { attempt, work, .. } => Some((*attempt, work.clone())),
                _ => None,
            });
            if stage == "sign" {
                assert!(signing.is_none(), "never signed: {routed:?}");
                assert_eq!(
                    engine.venue().failures,
                    [(Error::Revoked, Some(crate::Outcome::NotSent))]
                );
                continue;
            }
            let (attempt, input) = signing.expect("signing work while the authority holds");
            assert!(!host.revoke(), "the provider signs under a held guard");
            let permit = bound(&signed(&mut engine, 11., attempt, input));
            assert_eq!(host.held(), 0, "let go once signed");
            if stage == "claim" {
                assert!(host.revoke());
                let claim = engine.claim_http(12., permit);
                assert!(!matches!(claim, Ok(Claim::Released(_))), "{claim:?}");
                assert_eq!(engine.venue().receipts, 0, "nothing left");
                continue;
            }
            let claim = engine.claim_http(12., permit);
            assert_eq!(
                engine.venue().revoked_in_veto.get(),
                Some(false),
                "a revocation mid-claim waits for the release"
            );
            assert!(matches!(claim, Ok(Claim::Released(_))), "{claim:?}");
            assert_eq!(engine.venue().receipts, 1);
            assert_eq!(host.held(), 0);
            assert!(host.revoke(), "revocable once released");
        }
    }

    /// TEAL-872 (Codex r4 1): a host that took a signing attempt's guards with its work keeps them
    /// through the request's discard at its deadline, so a revocation waits for that work, which
    /// may still be signing; the control, guards left with the engine, lets go at the discard.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_signing_lease_outlives_its_requests_discard() {
        use crate::test_support::Revocable;
        for taken in [true, false] {
            let host = Revocable::default();
            let (mut engine, tokens) = start_with(
                Probe {
                    count: 1,
                    signed: true,
                    command: Some(7),
                    ..Probe::default()
                },
                |engine| assert!(engine.set_command_authority(0., 7, host.authority())),
            );
            let (attempt, _) = work(&route(&mut engine, tokens[0], 10.));
            let lease = taken.then(|| engine.take_signing_authority(attempt));
            assert_eq!(host.held(), 1);
            let request = tokens[0].attempt().request;
            let deadline = engine.io.core.managed_http[&request].lifecycle.deadline();
            let timer = engine.io.core.managed_http[&request].timer;
            engine.handle(deadline, Event::TimerFired { timer });
            assert!(
                !engine.io.core.managed_http.contains_key(&request),
                "discarded at its deadline"
            );
            if taken {
                assert!(
                    !host.revoke(),
                    "taken={taken}: the signing work still holds it"
                );
                drop(lease);
            } else {
                assert_eq!(host.held(), 0, "control: the engine let go at the discard");
            }
            assert!(host.revoke(), "taken={taken}");
        }
    }

    /// TEAL-872 (Codex r1 1): a request whose signing waits for pacing is refused at activation
    /// when its authority was revoked during the wait; no signing work is emitted.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_command_authority_revoked_during_a_pacing_wait_signs_nothing() {
        use crate::test_support::Revocable;
        let host = Revocable::default();
        let (mut engine, tokens) = start_with(
            Probe {
                count: 2,
                signed: true,
                command: Some(7),
                ..Probe::default()
            },
            |engine| assert!(engine.set_command_authority(0., 7, host.authority())),
        );
        let (attempt, input) = work(&route(&mut engine, tokens[0], 10.));
        let permit = bound(&signed(&mut engine, 11., attempt, input));
        assert!(matches!(
            engine.claim_http(12., permit),
            Ok(Claim::Released(_))
        ));
        let paced = route(&mut engine, tokens[1], 13.);
        assert!(
            !paced
                .iter()
                .any(|action| matches!(action, Action::Sign { .. })),
            "the second waits for pacing: {paced:?}"
        );
        assert!(host.revoke(), "nothing held while it waits");
        let timer = engine.io.core.managed_http[&tokens[1].attempt().request].timer;
        engine.handle(470., Event::TimerFired { timer });
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, Action::Sign { .. })),
            "never signed: {actions:?}"
        );
        assert_eq!(
            engine.venue().failures,
            [(Error::Revoked, Some(crate::Outcome::NotSent))]
        );
    }

    #[test]
    fn cancelled_hung_signed_read_emits_provider_cancellation_and_late_success_cannot_escape() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            command: Some(7),
            ..Probe::default()
        });
        let (attempt, input) = work(&route(&mut engine, tokens[0], 10.));
        // Completion is an existing authority's operation, not a duplicate
        // wire command borrowing its numeric ID.
        let context = engine
            .io
            .core
            .managed_http
            .get(&tokens[0].attempt().request)
            .unwrap()
            .delivery()
            .context;
        Cx {
            now: 11.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .done_context(&context, "null".into())
        .unwrap();
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(actions.iter().any(|a| matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Cancel { signing: Some(id), .. } if *id == attempt))));
        assert!(engine.io.core.managed_http.is_empty());
        assert!(engine.io.core.signing.next_work().is_none());
        let late = signed(&mut engine, 12., attempt, input);
        assert!(
            late.iter()
                .all(|a| !matches!(a, Action::Http(_) | Action::ManagedHttp(_)))
        );
        assert_eq!(engine.venue().receipts, 0);
        assert_eq!(engine.venue().responses, 0);
    }

    fn start(probe: Probe) -> (Engine<Probe>, Vec<Preparation>) {
        start_with(probe, |_| {})
    }
    /// `start` with the host's setup (an authority for the command it issues) done first.
    fn start_with(
        probe: Probe,
        setup: impl FnOnce(&mut Engine<Probe>),
    ) -> (Engine<Probe>, Vec<Preparation>) {
        let mut engine = crate::test_support::seeded_engine(probe);
        setup(&mut engine);
        engine.start(0.);
        let tokens = engine
            .drain_actions()
            .filter_map(|action| match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Prepare { preparation, .. } => Some(preparation),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        (engine, tokens)
    }
    fn bind(engine: &mut Engine<Probe>, token: Preparation, at: f64) -> Permit {
        engine.http_prepared(
            at,
            token,
            Prepared {
                id: token.attempt().request.0,
                expires_at: None,
            },
        );
        engine
            .drain_actions()
            .find_map(|action| match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Bind { permit, .. } => Some(permit),
                    _ => None,
                },
                _ => None,
            })
            .unwrap()
    }

    /// Use the public queue API; inspect only the resulting timer/token.
    fn mutation(
        engine: &mut Engine<Probe>,
        command: CommandId,
        at: f64,
    ) -> (Context, Preparation, TimerId) {
        queue_mutation(engine, command, at, false)
    }

    fn queue_mutation(
        engine: &mut Engine<Probe>,
        command: CommandId,
        at: f64,
        signed: bool,
    ) -> (Context, Preparation, TimerId) {
        let retry = if engine.venue.retry_refusal {
            RetryPolicy::DefinitiveRefusal
        } else {
            RetryPolicy::Never
        };
        // Issued as if dispatched from a placement command (or the chosen intent).
        let intent = engine
            .venue
            .mutation_intent
            .unwrap_or(crate::classify::Intent::Place);
        engine.io.core.request_contexts.dispatch = Some((command, intent));
        let mut cx = Cx {
            now: at,
            store: &mut engine.store,
            io: &mut engine.io,
        };
        let context = cx
            .http_context(
                Scope::Command(command),
                Policy {
                    operation: Operation::Mutation,
                    credential: signed.then(|| crate::request_context::Credential {
                        slot: CredentialSlot::Primary,
                        reference: crate::signing::KeyRef("fixture".into()),
                    }),
                    timeout_ms: 100,
                    pacing: None,
                    retry,
                },
            )
            .unwrap();
        cx.io.core.request_contexts.dispatch = None;
        let request = if signed {
            cx.request_signed_managed(
                context.clone(),
                None,
                Method::Post,
                "https://venue.test/write".into(),
                Some("{}".into()),
                Box::new(Recipe),
                Pending(context.clone()),
            )
        } else {
            cx.request_managed(
                context.clone(),
                None,
                Method::Post,
                "https://venue.test/write".into(),
                Some("{}".into()),
                Pending(context.clone()),
            )
        }
        .expect("public managed mutation must queue");
        let managed = cx.io.core.managed_http.get(&request).unwrap();
        (context, managed.lifecycle.preparation(), managed.timer)
    }

    #[test]
    fn store_release_veto_reads_final_snapshot_and_unwinds_claim() {
        let (mut engine, _) = start(Probe {
            store_veto: true,
            ..Probe::default()
        });
        let (_, token, _) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        engine.store.upsert_order(fixture_order("veto"));
        assert_eq!(engine.claim_http(2., permit), Err(Error::Revoked));
        assert!(engine.io.core.managed_http.is_empty());
        assert!(engine.io.pending.is_empty());
        assert!(
            !engine
                .io
                .core
                .http_responses
                .contains(token.attempt().request)
        );
        assert!(engine.venue.releases.is_empty());
        assert_eq!(
            engine.venue.failure_messages,
            ["current Store refuses this write"]
        );
        assert_eq!(
            engine.venue.failures,
            [(Error::Revoked, Some(crate::Outcome::NotSent))]
        );
        assert_eq!(
            engine.store.order("veto").unwrap().status,
            crate::model::OrderStatus::Open
        );
        engine.store.remove_orders(&["veto"]);
        let (_, next, _) = mutation(&mut engine, 8, 3.);
        let permit = bind(&mut engine, next, 4.);
        assert!(matches!(
            engine.claim_http(5., permit),
            Ok(Claim::Released(_))
        ));
        assert_eq!(engine.venue.releases.len(), 1);
    }

    #[test]
    fn default_release_veto_preserves_request_order_wire_and_release_clock() {
        let venue = crate::test_support::ProbeVenue::new(Probe::default(), |_, cx| {
            for suffix in ["first", "second"] {
                let context = cx
                    .http_context(
                        Scope::Background,
                        Policy {
                            operation: Operation::Read,
                            credential: None,
                            timeout_ms: 100,
                            pacing: None,
                            retry: RetryPolicy::Never,
                        },
                    )
                    .unwrap();
                cx.request_managed(
                    context.clone(),
                    None,
                    Method::Get,
                    format!("https://venue.test/{suffix}"),
                    None,
                    Pending(context),
                )
                .unwrap();
            }
        });
        let mut engine = crate::test_support::seeded_engine(venue);
        engine.start(0.);
        let packets = crate::test_support::prepared_actions(&mut engine, 15.)
            .into_iter()
            .filter_map(|action| {
                if let Action::Http(packet) = action {
                    Some(packet)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            packets
                .iter()
                .map(|packet| packet.url.as_str())
                .collect::<Vec<_>>(),
            ["https://venue.test/first", "https://venue.test/second"]
        );
        for packet in packets {
            assert_eq!(packet.method, Method::Get);
            assert!(packet.body.is_none());
            assert!(packet.headers.is_empty());
            assert_eq!(engine.http_release(packet.id).unwrap().time.raw_ms, 15.);
        }
    }

    fn fixture_order(id: &str) -> crate::model::Order {
        use crate::model::*;
        Order {
            id: id.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "X".into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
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

    fn fail_mutation(engine: &mut Engine<Probe>, context: &Context, at: f64) {
        Cx {
            now: at,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .fail_context(context, "original command deadline")
        .unwrap();
    }

    #[test]
    fn retired_mutation_retains_mid_body_and_reconciles_once_without_reopening_command() {
        let (mut engine, _) = start(Probe::default());
        engine
            .store
            .set_orders(vec![fixture_order("one"), fixture_order("two")]);
        let (context, token, timer) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        assert!(matches!(
            engine.claim_http(2., permit),
            Ok(Claim::Released(_))
        ));
        engine.handle(
            3.,
            Event::HttpStart {
                request: token.attempt().request,
                status: 200,
                headers: "header",
            },
        );
        engine.handle(
            4.,
            Event::HttpChunk {
                request: token.attempt().request,
                data: b"o",
            },
        );
        fail_mutation(&mut engine, &context, 5.);
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, error }) if error.outcome == Some(crate::Outcome::Unknown))).count(), 1);
        assert!(engine.io.pending.is_empty());
        assert!(engine.io.core.managed_http.is_empty());
        assert!(engine.io.core.incoming.is_empty());
        engine.handle(
            6.,
            Event::HttpChunk {
                request: token.attempt().request,
                data: b"k",
            },
        );
        engine.handle(
            7.,
            Event::HttpEnd {
                request: token.attempt().request,
            },
        );
        engine.handle(
            8.,
            Event::HttpEnd {
                request: token.attempt().request,
            },
        );
        engine.handle(101., Event::TimerFired { timer });
        assert_eq!(&*engine.venue.reconciliations.borrow(), &["ok"]);
        assert_eq!(
            engine.store.order("one").unwrap().status,
            crate::model::OrderStatus::Canceled
        );
        assert_eq!(
            engine.store.order("two").unwrap().status,
            crate::model::OrderStatus::Canceled
        );
        assert_eq!(engine.venue.responses, 0);
        assert!(engine.drain_actions().all(|a| !matches!(
            a,
            Action::Http(_) | Action::Notice(_) | Action::SetTimer { .. }
        )));
        assert!(
            !engine
                .io
                .core
                .http_responses
                .contains(token.attempt().request)
        );
    }

    #[test]
    fn newer_order_or_physical_write_fences_late_reconciliation() {
        for newer_write in [false, true] {
            let (mut engine, _) = start(Probe::default());
            engine
                .store
                .set_orders(vec![fixture_order("one"), fixture_order("two")]);
            let (context, token, _) = mutation(&mut engine, 7, 0.);
            let permit = bind(&mut engine, token, 1.);
            engine.claim_http(2., permit).unwrap();
            fail_mutation(&mut engine, &context, 3.);
            if newer_write {
                let (_, replacement, _) = mutation(&mut engine, 7, 4.);
                let permit = bind(&mut engine, replacement, 5.);
                engine.claim_http(6., permit).unwrap();
            } else {
                engine.store.upsert_order(fixture_order("unrelated"));
            }
            engine.drain_actions().for_each(drop);
            engine.handle(
                7.,
                Event::HttpResponse {
                    request: token.attempt().request,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "ok",
                    },
                },
            );
            assert_eq!(&*engine.venue.reconciliations.borrow(), &["ok"]);
            assert_eq!(
                engine.store.order("one").unwrap().status,
                crate::model::OrderStatus::Open
            );
            assert_eq!(
                engine.store.order("two").unwrap().status,
                crate::model::OrderStatus::Open
            );
            assert_eq!(engine.venue.responses, 0);
            assert!(engine.drain_actions().next().is_none());
        }
    }

    /// RUST_ORDER_FENCE_DOMAINS.md crossings 1-3: the late-ACK fence and the
    /// snapshot fence advance independently (crossing 4 is pinned in store.rs).
    #[test]
    fn late_ack_and_snapshot_fences_cross_independently() {
        #[derive(Clone, Copy, Debug)]
        enum Crossing {
            RowUpdate,
            SiblingPublish,
            AbsentRowInvalidation,
        }
        for crossing in [
            Crossing::RowUpdate,
            Crossing::SiblingPublish,
            Crossing::AbsentRowInvalidation,
        ] {
            let (mut engine, _) = start(Probe::default());
            engine
                .store
                .set_orders(vec![fixture_order("one"), fixture_order("two")]);
            let held = engine.store.begin_orders_snapshot().unwrap();
            let sibling = engine.store.begin_orders_snapshot().unwrap();
            let (context, token, _) = mutation(&mut engine, 7, 0.);
            let permit = bind(&mut engine, token, 1.);
            engine.claim_http(2., permit).unwrap();
            fail_mutation(&mut engine, &context, 3.);
            match crossing {
                Crossing::RowUpdate => engine.store.upsert_order(fixture_order("unrelated")),
                Crossing::SiblingPublish => assert!(
                    engine
                        .store
                        .commit_orders_snapshot([sibling], |current| current.to_vec())
                ),
                Crossing::AbsentRowInvalidation => engine.store.invalidate_order_snapshots(),
            }
            engine.drain_actions().for_each(drop);
            engine.handle(
                7.,
                Event::HttpResponse {
                    request: token.attempt().request,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "ok",
                    },
                },
            );
            let patched = matches!(crossing, Crossing::AbsentRowInvalidation);
            let status = if patched {
                crate::model::OrderStatus::Canceled
            } else {
                crate::model::OrderStatus::Open
            };
            assert_eq!(
                &*engine.venue.reconciliations.borrow(),
                &["ok"],
                "{crossing:?}"
            );
            assert_eq!(
                engine.store.order("one").unwrap().status,
                status,
                "{crossing:?}"
            );
            assert_eq!(
                engine.store.order("two").unwrap().status,
                status,
                "{crossing:?}"
            );
            assert_eq!(
                engine.store.orders_snapshot_current(&held),
                !patched,
                "{crossing:?}: only an explicit invalidation stales the held snapshot"
            );
        }
    }

    #[test]
    fn response_proof_guard_precedes_store_capable_codec_for_whole_and_split_replies() {
        let mut observed = Vec::new();
        for status in [408, 500, 503, 600, u16::MAX, 200] {
            for split in [false, true] {
                let (mut engine, _) = start(Probe {
                    hostile_response_patch: true,
                    ..Probe::default()
                });
                engine.store.set_orders(vec![fixture_order("one")]);
                let (_, token, _) = mutation(&mut engine, 7, 0.);
                let permit = bind(&mut engine, token, 1.);
                assert!(matches!(
                    engine.claim_http(2., permit),
                    Ok(Claim::Released(_))
                ));
                engine.drain_actions().for_each(drop);
                let request = token.attempt().request;
                if split {
                    engine.handle(
                        3.,
                        Event::HttpStart {
                            request,
                            status,
                            headers: "",
                        },
                    );
                    engine.handle(
                        4.,
                        Event::HttpChunk {
                            request,
                            data: b"o",
                        },
                    );
                    engine.handle(
                        5.,
                        Event::HttpChunk {
                            request,
                            data: b"k",
                        },
                    );
                    engine.handle(6., Event::HttpEnd { request });
                } else {
                    engine.handle(
                        6.,
                        Event::HttpResponse {
                            request,
                            response: Response {
                                status,
                                headers: "",
                                body: "ok",
                            },
                        },
                    );
                }
                let actions = engine.drain_actions().collect::<Vec<_>>();
                let unknown = actions
                    .iter()
                    .filter(|a| {
                        matches!(a,
                    Action::Notice(Notice::CommandFailed { command: 7, error })
                    if error.outcome == Some(crate::Outcome::Unknown))
                    })
                    .count();
                let done = actions
                    .iter()
                    .filter(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 7, .. })))
                    .count();
                observed.push((
                    status,
                    split,
                    engine.store.order("one").unwrap().status,
                    engine.venue.responses,
                    unknown,
                    done,
                ));
                assert!(engine.io.pending.is_empty());
                assert!(engine.io.core.managed_http.is_empty());
            }
        }
        let mut expected = Vec::new();
        for status in [408, 500, 503, 600, u16::MAX] {
            for split in [false, true] {
                expected.push((status, split, crate::model::OrderStatus::Open, 0, 1, 0));
            }
        }
        for split in [false, true] {
            expected.push((200, split, crate::model::OrderStatus::Canceled, 1, 0, 1));
        }
        assert_eq!(
            observed, expected,
            "unproven status must be intercepted before any Store-capable native callback"
        );
    }

    #[test]
    fn rate_bookkeeping_precedes_unknown_seal_and_blocks_a_second_command() {
        for header in ["retry-after", "x-ratelimit-retry-after-contract"] {
            let (mut engine, _) = start(Probe {
                rate_limit_header: Some(header),
                ..Probe::default()
            });
            let (_, first, _) = mutation(&mut engine, 7, 0.);
            let permit = bind(&mut engine, first, 1.);
            assert!(matches!(
                engine.claim_http(2., permit),
                Ok(Claim::Released(_))
            ));
            let (_, second, _) = mutation(&mut engine, 8, 2.);
            let held = bind(&mut engine, second, 3.);
            let headers = format!("{header}: 0.020\r\n");
            engine.handle(
                4.,
                Event::HttpResponse {
                    request: first.attempt().request,
                    response: Response {
                        status: 429,
                        headers: &headers,
                        body: "auth refused",
                    },
                },
            );
            let actions = engine.drain_actions().collect::<Vec<_>>();
            assert!(actions.iter().any(|action| matches!(action,
                Action::Notice(Notice::CommandFailed { command: 7, error })
                    if error.outcome == Some(crate::Outcome::Unknown))));
            assert_eq!(engine.venue.responses, 0, "no native mutation reducer");
            assert_eq!(engine.venue.rate_pause_until, 24., "{header}");
            assert!(
                engine.claim_http(5., held).is_err(),
                "held B cannot release during A's pause"
            );
            let (_, third, _) = mutation(&mut engine, 9, 23.);
            let permit = bind(&mut engine, third, 23.);
            assert!(
                matches!(engine.claim_http(24., permit), Ok(Claim::Released(_))),
                "an independent command can release at pause equality"
            );
        }
    }

    #[test]
    fn response_proof_guard_keeps_late_unproven_replies_out_of_reconciliation() {
        let mut observed = Vec::new();
        for status in [408, 500, 503, 600, u16::MAX, 200] {
            let (mut engine, _) = start(Probe::default());
            engine
                .store
                .set_orders(vec![fixture_order("one"), fixture_order("two")]);
            let (context, token, timer) = mutation(&mut engine, 7, 0.);
            let permit = bind(&mut engine, token, 1.);
            assert!(matches!(
                engine.claim_http(2., permit),
                Ok(Claim::Released(_))
            ));
            fail_mutation(&mut engine, &context, 3.);
            let actions = engine.drain_actions().collect::<Vec<_>>();
            assert_eq!(
                actions
                    .iter()
                    .filter(|a| matches!(a,
                Action::Notice(Notice::CommandFailed { command: 7, error })
                if error.outcome == Some(crate::Outcome::Unknown)))
                    .count(),
                1
            );
            engine.handle(
                4.,
                Event::HttpResponse {
                    request: token.attempt().request,
                    response: Response {
                        status,
                        headers: "",
                        body: "ok",
                    },
                },
            );
            engine.handle(101., Event::TimerFired { timer });
            observed.push((
                status,
                engine.store.order("one").unwrap().status,
                engine.store.order("two").unwrap().status,
                engine.venue.reconciliations.borrow().len(),
            ));
            assert_eq!(engine.venue.responses, 0);
            assert!(engine.venue.evidence_owners.borrow().is_empty());
            assert!(engine.venue.discarded_owners.is_empty());
            assert!(engine.drain_actions().next().is_none());
            assert!(engine.io.pending.is_empty());
            assert!(engine.io.core.managed_http.is_empty());
        }
        let mut expected = [408, 500, 503, 600, u16::MAX]
            .map(|status| {
                (
                    status,
                    crate::model::OrderStatus::Open,
                    crate::model::OrderStatus::Open,
                    0,
                )
            })
            .to_vec();
        expected.push((
            200,
            crate::model::OrderStatus::Canceled,
            crate::model::OrderStatus::Canceled,
            1,
        ));
        assert_eq!(
            observed, expected,
            "retired unproven response cannot gain reconciliation Store authority"
        );
    }

    #[test]
    fn response_proof_capture_is_once_and_never_authentication_authority() {
        for status in [408, 503, 200] {
            let (mut engine, _) = start(Probe {
                capture_auth_details: true,
                ..Probe::default()
            });
            let (context, token, _) = mutation(&mut engine, 7, 0.);
            Cx {
                now: 0.,
                store: &mut engine.store,
                io: &mut engine.io,
            }
            .tag_account_read(
                token.attempt().request,
                CredentialSlot::Primary,
                AccountReadScope::Orders,
            );
            let permit = bind(&mut engine, token, 1.);
            engine.claim_http(2., permit).unwrap();
            engine.drain_actions().for_each(drop);
            for at in [3., 4.] {
                engine.handle(
                    at,
                    Event::HttpResponse {
                        request: token.attempt().request,
                        response: Response {
                            status,
                            headers: "",
                            body: "authentication refused",
                        },
                    },
                );
            }
            let actions = engine.drain_actions().collect::<Vec<_>>();
            if status == 200 {
                assert!(engine.venue.evidence_owners.borrow().is_empty());
                assert!(engine.venue.discarded_owners.is_empty());
                assert_eq!(engine.venue.auth_observations.get(), 1);
                assert_eq!(engine.venue.responses, 1);
                assert_eq!(
                    actions
                        .iter()
                        .filter(|action| matches!(
                            action,
                            Action::Notice(Notice::AccountAuth { .. })
                        ))
                        .count(),
                    1
                );
            } else {
                assert_eq!(*engine.venue.evidence_owners.borrow(), [context.owner()]);
                assert_eq!(engine.venue.discarded_owners, [context.owner()]);
                assert_eq!(engine.venue.auth_observations.get(), 0);
                assert_eq!(engine.health().auth_failures, 0);
                assert_eq!(engine.venue.responses, 0);
                assert!(!actions.iter().any(|action| matches!(
                    action,
                    Action::Notice(Notice::AccountAuth { .. } | Notice::CommandDone { .. })
                )));
                let errors: Vec<_> = actions
                    .iter()
                    .filter_map(|action| match action {
                        Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
                        _ => None,
                    })
                    .collect();
                assert_eq!(errors.len(), 1);
                let error = errors[0];
                assert_eq!(error.outcome, Some(crate::Outcome::Unknown));
                assert_eq!(
                    error.kind,
                    Some(if status == 408 {
                        ErrorKind::Timeout
                    } else {
                        ErrorKind::VenueUnavailable
                    })
                );
                assert_eq!(error.venue_code.as_deref(), Some("10004"));
                assert_eq!(
                    error.venue_message.as_deref(),
                    Some("authentication refused")
                );
                let partial = error.partial.as_ref().unwrap();
                assert_eq!(partial.order_ids, ["native-evidence"]);
                assert_eq!(partial.total, None);
                assert_eq!(partial.failed_index, None);
            }
            assert!(engine.io.core.http_delivery.is_none());
            assert!(engine.io.pending.is_empty());
            assert!(engine.io.core.managed_http.is_empty());
        }
    }

    #[test]
    fn unproven_seal_keeps_prior_facts_and_retires_siblings_without_touching_reused_owner() {
        for partial in [false, true] {
            let (mut engine, _) = start(Probe {
                hold_write_fact: Some(partial),
                capture_auth_details: true,
                ..Probe::default()
            });
            let (original, prior, _) = mutation(&mut engine, 7, 0.);
            let permit = bind(&mut engine, prior, 1.);
            engine.claim_http(2., permit).unwrap();
            engine.handle(
                3.,
                Event::HttpResponse {
                    request: prior.attempt().request,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "ok",
                    },
                },
            );
            let (_, trigger, _) = mutation(&mut engine, 7, 4.);
            let permit = bind(&mut engine, trigger, 5.);
            engine.claim_http(6., permit).unwrap();
            let (_, sibling, _) = mutation(&mut engine, 7, 7.);
            let permit = bind(&mut engine, sibling, 8.);
            engine.claim_http(9., permit).unwrap();
            let (_, queued, _) = mutation(&mut engine, 7, 10.);
            let (_, parked, _) = queue_mutation(&mut engine, 7, 11., true);
            let (attempt, signing_work) = work(&route(&mut engine, parked, 12.));
            engine.drain_actions().for_each(drop);
            engine.handle(
                13.,
                Event::HttpResponse {
                    request: trigger.attempt().request,
                    response: Response {
                        status: 503,
                        headers: "",
                        body: "unproven",
                    },
                },
            );
            let actions = engine.drain_actions().collect::<Vec<_>>();
            let errors: Vec<_> = actions
                .iter()
                .filter_map(|action| match action {
                    Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
                    _ => None,
                })
                .collect();
            assert_eq!(errors.len(), 1);
            assert_eq!(errors[0].outcome, Some(crate::Outcome::Unknown));
            let ids = &errors[0].partial.as_ref().unwrap().order_ids;
            assert_eq!(ids.len(), 2);
            assert!(ids.iter().any(|id| id == "prior-native"));
            assert!(ids.iter().any(|id| id == "native-evidence"));
            assert_eq!(*engine.venue.evidence_owners.borrow(), [original.owner()]);
            assert_eq!(engine.venue.discarded_owners, [original.owner()]);
            for token in [queued, parked] {
                assert!(actions.iter().any(|action| matches!(action,
                    Action::ManagedHttp(action) if matches!(action.as_ref(),
                    HttpAction::Cancel { preparation, .. } if *preparation == token))));
            }
            assert!(engine.io.pending.is_empty());
            assert!(engine.io.core.managed_http.is_empty());
            assert_eq!(engine.venue.releases.len(), 3);
            // Reusing the numeric command gives a new owner generation. Old
            // responses and provider completions cannot discard or seal it.
            let (current, fresh, _) = mutation(&mut engine, 7, 14.);
            assert_ne!(current.owner(), original.owner());
            let _ = signed(&mut engine, 15., attempt, signing_work);
            engine.handle(
                16.,
                Event::HttpResponse {
                    request: sibling.attempt().request,
                    response: Response {
                        status: 503,
                        headers: "",
                        body: "late",
                    },
                },
            );
            assert_eq!(*engine.venue.evidence_owners.borrow(), [original.owner()]);
            assert_eq!(engine.venue.discarded_owners, [original.owner()]);
            assert!(engine.venue.reconciliations.borrow().is_empty());
            assert_eq!(engine.io.core.managed_http.len(), 1);
            assert!(
                engine
                    .io
                    .core
                    .managed_http
                    .contains_key(&fresh.attempt().request)
            );
            assert!(!engine.drain_actions().any(|action| matches!(
                action,
                Action::Notice(Notice::CommandFailed { .. } | Notice::CommandDone { .. })
            )));
            fail_mutation(&mut engine, &current, 17.);
        }
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn unproven_seal_sends_its_deferred_cancel_once() {
        let (mut engine, _) = start(Probe::default());
        engine
            .io
            .core
            .order_locks
            .acquire(
                &Command::PlaceOrders {
                    command: 7,
                    orders: vec![],
                },
                &engine.store,
            )
            .unwrap();
        assert!(engine.io.core.order_locks.defer(
            &Command::CancelSymbolOrders {
                command: 8,
                symbol: String::new(),
            },
            None
        ));
        let (_, token, _) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        engine.claim_http(2., permit).unwrap();
        for at in [3., 4.] {
            engine.handle(
                at,
                Event::HttpResponse {
                    request: token.attempt().request,
                    response: Response {
                        status: 503,
                        headers: "",
                        body: "unproven",
                    },
                },
            );
        }
        assert_eq!(engine.venue.command_calls, vec![8]);
        assert_eq!(engine.venue.responses, 0);
        assert!(engine.io.core.http_delivery.is_none());
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action,
            Action::Notice(Notice::CommandFailed { command: 7, error })
            if error.outcome == Some(crate::Outcome::Unknown)))
                .count(),
            1
        );
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(
                    action,
                    Action::Notice(Notice::CommandFailed { command: 8, .. })
                ))
                .count(),
            0
        );
    }

    #[test]
    fn timer_before_response_is_unknown_and_response_before_timer_succeeds_once() {
        for timer_first in [true, false] {
            let (mut engine, _) = start(Probe::default());
            let (_, token, timer) = mutation(&mut engine, 7, 0.);
            let permit = bind(&mut engine, token, 1.);
            engine.claim_http(2., permit).unwrap();
            if timer_first {
                engine.handle(100., Event::TimerFired { timer });
            }
            engine.handle(
                if timer_first { 101. } else { 3. },
                Event::HttpResponse {
                    request: token.attempt().request,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "ok",
                    },
                },
            );
            engine.handle(102., Event::TimerFired { timer });
            let actions = engine.drain_actions().collect::<Vec<_>>();
            assert_eq!(
                actions
                    .iter()
                    .filter(|a| matches!(
                        a,
                        Action::Notice(Notice::CommandFailed { .. } | Notice::CommandDone { .. })
                    ))
                    .count(),
                1
            );
            assert_eq!(engine.venue.responses, usize::from(!timer_first));
            assert_eq!(
                engine.venue.reconciliations.borrow().len(),
                usize::from(timer_first)
            );
            assert!(engine.io.pending.is_empty());
            assert!(engine.io.core.managed_http.is_empty());
        }
    }

    #[test]
    fn mutation_capture_and_streaming_refusals_precede_admission_and_physical_send() {
        for refuse_capture in [false, true] {
            let (mut engine, _) = start(Probe {
                refuse_capture,
                ..Probe::default()
            });
            let (_, token, _) = mutation(&mut engine, 7, 0.);
            let permit = bind(&mut engine, token, 1.);
            if !refuse_capture {
                engine.io.core.streams.insert(
                    token.attempt().request,
                    (ArrayAt::Root, ItemCheck::Splitter),
                );
            }
            assert_eq!(engine.claim_http(2., permit), Err(Error::Invalid));
            assert!(engine.venue.releases.is_empty());
            assert!(
                !engine
                    .io
                    .core
                    .http_responses
                    .contains(token.attempt().request)
            );
            assert!(engine.drain_actions().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { error, .. }) if error.outcome == Some(crate::Outcome::NotSent))));
        }
    }

    #[test]
    fn active_mutation_resets_auth_scope_and_counts_http_status_but_late_ack_does_neither() {
        let (mut engine, _) = start(Probe {
            auth_reject: true,
            ..Probe::default()
        });
        for (command, status) in [(6, 403), (7, 429), (8, 503)] {
            // A native auth refusal is credential evidence only on a signed write.
            let (_, token, _) = queue_mutation(&mut engine, command, 0., true);
            let (attempt, input) = work(&route(&mut engine, token, 1.));
            let permit = bound(&signed(&mut engine, 1., attempt, input));
            engine.claim_http(2., permit).unwrap();
            engine.io.core.auth_failure_counted = true;
            #[cfg(feature = "order-locks")]
            {
                engine.io.core.order_response_token = Some(123);
            }
            engine.handle(
                3.,
                Event::HttpResponse {
                    request: token.attempt().request,
                    response: Response {
                        status,
                        headers: "",
                        body: "denied",
                    },
                },
            );
            assert_eq!(engine.health().auth_failures, 1);
            if status != 403 {
                assert!(!engine.io.core.auth_failure_counted);
                let actions = engine.drain_actions().collect::<Vec<_>>();
                assert!(actions.iter().any(|action| matches!(action,
                    Action::Notice(Notice::CommandFailed { command: failed, error })
                    if *failed == command
                        && error.kind == Some(if status == 429 { ErrorKind::RateLimited } else { ErrorKind::VenueUnavailable })
                        && error.outcome == Some(crate::Outcome::Unknown))));
            }
        }
        assert_eq!(engine.health().auth_failures, 1);
        assert_eq!(engine.health().rate_limited, 1);
        assert_eq!(engine.health().http_failures, 1);
        let (context, token, _) = mutation(&mut engine, 9, 4.);
        let permit = bind(&mut engine, token, 5.);
        engine.claim_http(6., permit).unwrap();
        fail_mutation(&mut engine, &context, 7.);
        engine.drain_actions().for_each(drop);
        let health = engine.health().clone();
        engine.handle(
            8.,
            Event::HttpResponse {
                request: token.attempt().request,
                response: Response {
                    status: 429,
                    headers: "",
                    body: "denied",
                },
            },
        );
        assert_eq!(engine.health(), &health);
        assert_eq!(engine.venue.responses, 1);
        assert_eq!(engine.venue.reconciliations.borrow().len(), 0);
        assert!(engine.drain_actions().next().is_none());
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn active_mutation_completion_drains_deferred_order_locks_without_an_unrelated_event() {
        let (mut engine, _) = start(Probe::default());
        let placing = Command::PlaceOrders {
            command: 7,
            orders: vec![],
        };
        engine
            .io
            .core
            .order_locks
            .acquire(&placing, &engine.store)
            .unwrap();
        assert!(engine.io.core.order_locks.defer(
            &Command::CancelSymbolOrders {
                command: 8,
                symbol: String::new()
            },
            None
        ));
        let (_, token, _) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        engine.claim_http(2., permit).unwrap();
        engine.handle(
            3.,
            Event::HttpResponse {
                request: token.attempt().request,
                response: Response {
                    status: 200,
                    headers: "",
                    body: "ok",
                },
            },
        );
        assert_eq!(engine.venue.command_calls, vec![8]);
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn managed_read_callback_cannot_hold_back_a_deferred_cancel_after_an_unknown_placement() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            command: Some(9),
            ..Probe::default()
        });
        engine
            .io
            .core
            .order_locks
            .acquire(
                &Command::PlaceOrders {
                    command: 7,
                    orders: vec![],
                },
                &engine.store,
            )
            .unwrap();
        engine.io.core.order_locks.note_write();
        assert!(engine.io.core.order_locks.defer(
            &Command::CancelSymbolOrders {
                command: 8,
                symbol: String::new()
            },
            None
        ));
        engine.io.core.order_locks.finish(7, true);
        let permit = bind(&mut engine, tokens[0], 1.);
        engine.claim_http(2., permit).unwrap();
        engine.handle(
            3.,
            Event::HttpResponse {
                request: tokens[0].attempt().request,
                response: Response {
                    status: 200,
                    headers: "",
                    body: "[]",
                },
            },
        );
        assert_eq!(
            (engine.venue.command_calls.iter())
                .filter(|id| **id == 8)
                .count(),
            1
        );
        assert_eq!(engine.venue.responses, 1);
        assert!(engine.io.core.http_delivery.is_none());
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn pre_send_refusal_releases_a_deferred_command_without_waiting_for_an_event() {
        let (mut engine, _) = start(Probe {
            refuse_capture: true,
            ..Probe::default()
        });
        engine
            .io
            .core
            .order_locks
            .acquire(
                &Command::PlaceOrders {
                    command: 7,
                    orders: vec![],
                },
                &engine.store,
            )
            .unwrap();
        assert!(engine.io.core.order_locks.defer(
            &Command::CancelSymbolOrders {
                command: 8,
                symbol: String::new()
            },
            None
        ));
        let (_, token, _) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        assert_eq!(engine.claim_http(2., permit), Err(Error::Invalid));
        assert_eq!(engine.venue.command_calls, vec![8]);
        assert!(engine.venue.releases.is_empty());
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn managed_lock_uncertainty_uses_the_sealed_journal_not_the_presence_of_an_error() {
        use crate::request_context::WriteResult;
        for state in 0..4 {
            let (mut engine, _) = start(Probe::default());
            engine
                .io
                .core
                .order_locks
                .acquire(
                    &Command::PlaceOrders {
                        command: 7,
                        orders: vec![],
                    },
                    &engine.store,
                )
                .unwrap();
            let (first, first_token, _) = mutation(&mut engine, 7, 0.);
            if state != 0 {
                let permit = bind(&mut engine, first_token, 1.);
                engine.claim_http(2., permit).unwrap();
            }
            if state == 1 || state == 2 {
                let delivery = engine
                    .io
                    .core
                    .managed_http
                    .get(&first_token.attempt().request)
                    .unwrap()
                    .delivery();
                engine
                    .io
                    .core
                    .request_contexts
                    .result(
                        &delivery,
                        if state == 1 {
                            WriteResult::Rejected(VenueError::new("native refusal"))
                        } else {
                            WriteResult::Accepted {
                                order_ids: vec!["accepted".into()],
                            }
                        },
                    )
                    .unwrap();
            }
            if state == 2 {
                let (_, second, _) = mutation(&mut engine, 7, 3.);
                let permit = bind(&mut engine, second, 4.);
                engine.claim_http(5., permit).unwrap();
                let delivery = engine
                    .io
                    .core
                    .managed_http
                    .get(&second.attempt().request)
                    .unwrap()
                    .delivery();
                engine
                    .io
                    .core
                    .request_contexts
                    .result(
                        &delivery,
                        WriteResult::Rejected(VenueError::new("native refusal")),
                    )
                    .unwrap();
            }
            // A legacy venue helper is not managed write evidence. In
            // particular it cannot clear the unresolved fourth case's fence.
            Cx {
                now: 6.,
                store: &mut engine.store,
                io: &mut engine.io,
            }
            .placement_resolved(7);
            fail_mutation(&mut engine, &first, 6.);
            assert_eq!(engine.io.core.order_locks.uncertain(""), state == 3);
            let error = engine
                .drain_actions()
                .find_map(|a| match a {
                    Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
                    _ => None,
                })
                .unwrap();
            assert_eq!(
                error.outcome,
                [
                    Some(crate::Outcome::NotSent),
                    Some(crate::Outcome::Rejected),
                    None,
                    Some(crate::Outcome::Unknown)
                ][state]
            );
        }
    }

    #[cfg(feature = "order-locks")]
    fn _cx_has_custody(cx: &Cx<'_, Pending>) -> bool {
        cx.io.core.http_delivery.is_some()
            || cx.io.core.order_response_token.is_some()
            || cx.io.core.command_entry.is_some()
    }

    /// Seal `command` (held under `lock`) as an uncertain write at `at`.
    #[cfg(feature = "order-locks")]
    fn seal_uncertain(engine: &mut Engine<Probe>, lock: &Command, at: f64, error: VenueError) {
        let id = lock.completion_id().unwrap();
        engine
            .io
            .core
            .order_locks
            .acquire(lock, &engine.store)
            .unwrap();
        let (context, token, _) = mutation(engine, id, at);
        let permit = bind(engine, token, at);
        engine.claim_http(at, permit).unwrap();
        Cx {
            now: at,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .fail_context(&context, error)
        .unwrap();
        engine.finish_event_scope(at);
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn a_managed_unknown_placement_fences_its_symbol_until_reconciled() {
        let place = |command, symbol: &str| Command::PlaceOrders {
            command,
            orders: vec![
                serde_json::from_str(&format!(
                    r#"{{"symbol":"{symbol}","type":"limit","side":"buy","amount":1,"price":1}}"#
                ))
                .unwrap(),
            ],
        };
        let (mut engine, _) = start(Probe::default());
        engine.io.core.order_locks = crate::order_locks::OrderLocks::fencing_placements(true);
        // A read dispatched before the write: its answer cannot vouch for the placement.
        let stale = engine.io.core.order_locks.token();
        // A released managed placement that seals Unknown (a lost 503 answer).
        seal_uncertain(
            &mut engine,
            &place(7, "BTCUSDT"),
            6.,
            VenueError::new("lost"),
        );
        assert!(engine.io.core.order_locks.uncertain("BTCUSDT"));
        assert_eq!(
            engine.venue.reconciles,
            vec![Some(vec!["BTCUSDT".to_owned()])],
            "the Unknown seal asks for its reconcile at once"
        );
        let locks = &mut engine.io.core.order_locks;
        assert_eq!(
            locks.acquire(&place(8, "BTCUSDT"), &engine.store),
            Err(crate::order_locks::Refusal::Uncertain(8)),
            "a retry cannot duplicate the possibly placed order"
        );
        assert!(locks.acquire(&place(9, "ETHUSDT"), &engine.store).is_ok());
        assert!(
            locks
                .acquire(
                    &Command::CancelOrders {
                        command: 10,
                        ids: vec!["resting".into()],
                    },
                    &engine.store,
                )
                .is_ok(),
            "a cancel is still admitted"
        );
        locks.reconciled(Some("BTCUSDT"), stale);
        assert_eq!(
            locks.acquire(&place(11, "BTCUSDT"), &engine.store),
            Err(crate::order_locks::Refusal::Uncertain(11)),
            "a stale read does not release the fence"
        );
        // A fresh read for the symbol, after the write, releases the fence.
        let token = locks.token();
        locks.reconciled(Some("BTCUSDT"), token);
        assert!(!locks.uncertain("BTCUSDT"));
        assert!(locks.acquire(&place(12, "BTCUSDT"), &engine.store).is_ok());
    }

    /// The write ends by its own answer, long after the last event the engine stamped.
    #[cfg(feature = "order-locks")]
    #[test]
    fn the_wait_for_a_late_order_starts_when_its_write_turned_unknown() {
        let wait = crate::frame_fed::FENCE_GRACE_MS;
        let (mut engine, _) = start(Probe::default());
        engine.io.core.order_locks = crate::order_locks::OrderLocks::fencing_placements(true);
        engine.settle_unknown_orders_for(wait);
        let place = Command::PlaceOrders {
            command: 7,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":1}"#,
                )
                .unwrap(),
            ],
        };
        assert_ne!(engine.io.core.order_locks.clock, 2_600.);
        seal_uncertain(&mut engine, &place, 2_600., VenueError::new("lost"));
        assert_eq!(
            engine.io.core.order_locks.settles_next(),
            Some(2_600. + wait)
        );
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn a_fenced_symbol_re_asks_its_reconcile_with_bounded_backoff_until_released() {
        let place = Command::PlaceOrders {
            command: 7,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":1}"#,
                )
                .unwrap(),
            ],
        };
        let (mut engine, _) = start(Probe::default());
        engine.io.core.order_locks = crate::order_locks::OrderLocks::fencing_placements(true);
        seal_uncertain(&mut engine, &place, 6., VenueError::new("lost"));
        let btc = Some(vec!["BTCUSDT".to_owned()]);
        assert_eq!(engine.venue.reconciles, vec![btc.clone()], "asked at once");
        // Each reconcile read fails; the engine re-asks 1 s, 2 s, 4 s ... capped at 30 s.
        let mut at = 6.;
        let mut gaps = Vec::new();
        for _ in 0..8 {
            let (timer, due) = engine.reconcile_timer.expect("a re-ask is armed");
            gaps.push(due - at);
            at = due;
            engine.handle(at, Event::TimerFired { timer });
        }
        assert_eq!(
            gaps,
            [
                1_000., 2_000., 4_000., 8_000., 16_000., 30_000., 30_000., 30_000.
            ]
        );
        assert_eq!(engine.venue.reconciles.len(), 9);
        assert!(engine.venue.reconciles.iter().all(|scope| *scope == btc));
        // The seal's ask is not a re-ask; every backoff call is.
        assert!(!engine.venue.reasks[0]);
        assert!(engine.venue.reasks[1..].iter().all(|reask| *reask));
        // A fresh read releases the fence and the re-asks stop.
        let token = engine.io.core.order_locks.token();
        engine
            .io
            .core
            .order_locks
            .reconciled(Some("BTCUSDT"), token);
        let (timer, due) = engine.reconcile_timer.expect("the last re-ask is armed");
        engine.handle(due, Event::TimerFired { timer });
        assert_eq!(engine.venue.reconciles.len(), 9, "no re-ask after release");
        assert!(engine.reconcile_timer.is_none());
        assert!(engine.io.core.fence_reread.is_none());
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn unlocked_uncertain_writes_full_read_and_waits_are_bounded() {
        // A managed write the order lock never held still reconciles in full.
        let (mut engine, _) = start(Probe::default());
        let (context, token, _) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        engine.claim_http(1., permit).unwrap();
        Cx {
            now: 6.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .fail_context(&context, VenueError::new("lost"))
        .unwrap();
        engine.finish_event_scope(6.);
        assert_eq!(engine.venue.reconciles, vec![None]);

        // A venue-supplied wait is capped at the engine maximum.
        let (mut engine, _) = start(Probe::default());
        let (context, token, _) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        engine.claim_http(1., permit).unwrap();
        let huge = VenueError::new("slow down")
            .kind(crate::ErrorKind::RateLimited)
            .retry_after_ms(1e12);
        Cx {
            now: 6.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .fail_context(&context, huge)
        .unwrap();
        engine.finish_event_scope(6.);
        let (_, at) = engine.reconcile_timer.unwrap();
        assert_eq!(at, 6. + crate::startup::MAX_RATE_LIMIT_PAUSE_MS);

        // A non-finite seal time is due at the next drain, never wedged.
        engine.io.queue_reconcile(None, f64::NAN);
        engine.finish_event_scope(7.);
        assert_eq!(engine.venue.reconciles, vec![None]);
    }

    #[cfg(feature = "order-locks")]
    #[test]
    // It used to refuse new orders until the read, too. A cancel cannot create an order, so
    // there is no duplicate to guard against (TEAL-1279); only the one read is left.
    fn an_absent_order_cancel_reconciles_exactly_once_and_blocks_nothing() {
        let place = |command| Command::PlaceOrders {
            command,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":1}"#,
                )
                .unwrap(),
            ],
        };
        use crate::classify::{
            CodeTable, Intent, Key, Native, NativeCode, Row, SatisfiedIntent, Verdict,
        };
        const GONE: CodeTable = CodeTable {
            rows: &[Row {
                key: Key::Int(110001),
                verdict: Verdict::Satisfied(SatisfiedIntent::Cancel),
                only: Some(Intent::Cancel),
            }],
            success: &[],
            unlisted: Verdict::Refused(crate::ErrorKind::Rejected),
            status: &[],
        };
        let native = Native {
            code: NativeCode::Int(110001),
            message: "order not exists",
        };
        for intent in [Intent::Cancel, Intent::Place] {
            let (mut engine, _) = start(Probe {
                mutation_intent: Some(intent),
                ..Probe::default()
            });
            engine.io.core.order_locks = crate::order_locks::OrderLocks::fencing_placements(true);
            let (context, token, _) = mutation(&mut engine, 7, 0.);
            let permit = bind(&mut engine, token, 1.);
            engine.claim_http(1., permit).unwrap();
            let delivery = engine
                .io
                .core
                .managed_http
                .get(&token.attempt().request)
                .unwrap()
                .delivery();
            engine.io.core.http_delivery = Some(delivery);
            engine.io.core.http_write_reply = Some((200, String::new()));
            let (verdict, _) = Cx {
                now: 2.,
                store: &mut engine.store,
                io: &mut engine.io,
            }
            .http_write_failure(&context, &GONE, Some(&native), "order not exists", None)
            .unwrap();
            engine.io.core.http_write_reply = None;
            engine.io.core.http_delivery = None;
            engine.finish_event_scope(2.);
            if intent != Intent::Cancel {
                // Outside a cancel the absent-order row never applies.
                assert_eq!(verdict, Verdict::Refused(crate::ErrorKind::Rejected));
                assert!(engine.venue.reconciles.is_empty());
                assert!(!engine.io.core.order_locks.uncertain("BTCUSDT"));
                continue;
            }
            assert_eq!(verdict, Verdict::Satisfied(SatisfiedIntent::Cancel));
            assert_eq!(engine.venue.reconciles, vec![None], "exactly one read");
            let locks = &mut engine.io.core.order_locks;
            assert!(!locks.uncertain("BTCUSDT"));
            assert!(locks.acquire(&place(8), &engine.store).is_ok());
            locks.finish(8, false);
            assert_eq!(locks.uncertain_epochs().count(), 1, "the read is owed");
            engine.finish_event_scope(3.);
            assert_eq!(engine.venue.reconciles.len(), 1, "never asked twice");
            // A read that never answers is asked for again, like any other.
            let (timer, due) = engine.reconcile_timer.expect("a re-ask is armed");
            engine.handle(due, Event::TimerFired { timer });
            assert_eq!(engine.venue.reconciles.len(), 2);
            engine.io.core.order_response_token = Some(engine.io.core.order_locks.token());
            Cx {
                now: 4.,
                store: &mut engine.store,
                io: &mut engine.io,
            }
            .orders_reconciled(None);
            engine.io.core.order_response_token = None;
            assert_eq!(engine.io.core.order_locks.uncertain_epochs().count(), 0);
        }
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn an_absent_order_never_loosens_an_unconfirmed_one() {
        let btc = ["BTCUSDT".to_owned()];
        for absent_first in [true, false] {
            for all in [true, false] {
                let mut locks = crate::order_locks::OrderLocks::fencing_placements(true);
                let absent = (!all).then_some(&btc[..]);
                if absent_first {
                    locks.mark_uncertain(absent, false);
                    assert!(!locks.uncertain("BTCUSDT") && !locks.uncertain(""));
                }
                locks.fence(Some(&btc));
                let before = locks.token();
                if !absent_first {
                    locks.mark_uncertain(absent, false);
                }
                assert!(locks.uncertain("BTCUSDT") && locks.uncertain(""));
                assert!(!locks.uncertain("ETHUSDT"), "the other market stays open");
                // A read from before the write clears nothing it cannot speak for.
                locks.reconciled(None, before - 1);
                assert!(locks.uncertain("BTCUSDT"));
                locks.reconciled(None, locks.token());
                assert!(!locks.uncertain("BTCUSDT"));
                assert_eq!(locks.uncertain_epochs().count(), 0);
            }
        }
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn an_absent_order_under_a_held_placement_reconciles_after_it_finishes() {
        use crate::classify::{
            CodeTable, Intent, Key, Native, NativeCode, Row, SatisfiedIntent, Verdict,
        };
        const GONE: CodeTable = CodeTable {
            rows: &[Row {
                key: Key::Int(110001),
                verdict: Verdict::Satisfied(SatisfiedIntent::Cancel),
                only: Some(Intent::Cancel),
            }],
            success: &[],
            unlisted: Verdict::Refused(crate::ErrorKind::Rejected),
            status: &[],
        };
        // A placement's conflict-cancel leg (classified as Cancel) under its
        // own held placing lock on BTCUSDT.
        let (mut engine, _) = start(Probe {
            mutation_intent: Some(Intent::Cancel),
            ..Probe::default()
        });
        let place = Command::PlaceOrders {
            command: 7,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":1}"#,
                )
                .unwrap(),
            ],
        };
        engine
            .io
            .core
            .order_locks
            .acquire(&place, &engine.store)
            .unwrap();
        let (context, token, _) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        engine.claim_http(1., permit).unwrap();
        let delivery = engine
            .io
            .core
            .managed_http
            .get(&token.attempt().request)
            .unwrap()
            .delivery();
        engine.io.core.http_delivery = Some(delivery);
        engine.io.core.http_write_reply = Some((200, String::new()));
        let native = Native {
            code: NativeCode::Int(110001),
            message: "order not exists",
        };
        Cx {
            now: 2.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .http_write_failure(&context, &GONE, Some(&native), "order not exists", None)
        .unwrap();
        engine.io.core.http_write_reply = None;
        engine.io.core.http_delivery = None;
        engine.finish_event_scope(2.);
        assert!(
            engine.io.core.order_locks.uncertain("BTCUSDT"),
            "fenced at once"
        );
        assert!(
            engine.venue.reconciles.is_empty(),
            "a read now could not clear the held placement's fence"
        );
        Cx {
            now: 3.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .fail_context(&context, "placement finished")
        .unwrap();
        engine.finish_event_scope(3.);
        assert_eq!(
            engine.venue.reconciles,
            vec![Some(vec!["BTCUSDT".to_owned()])],
            "exactly one read once the placement finished"
        );
        engine.io.core.order_response_token = Some(engine.io.core.order_locks.token());
        Cx {
            now: 4.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .orders_reconciled(Some("BTCUSDT"));
        engine.io.core.order_response_token = None;
        assert!(
            !engine.io.core.order_locks.uncertain("BTCUSDT"),
            "the read clears it"
        );
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn a_paged_census_releases_only_marks_its_first_page_saw() {
        let (mut engine, _) = start(Probe::default());
        let release = |engine: &mut Engine<Probe>, token: u64, epoch: Option<u64>| {
            engine.io.core.order_response_token = Some(token);
            let mut cx = Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            match epoch {
                Some(epoch) => cx.orders_reconciled_since(None, epoch),
                None => cx.orders_reconciled(None),
            }
            engine.io.core.order_response_token = None;
        };
        let eth = || Some(vec!["ETHUSDT".to_owned()]);
        // The census's first page leaves; then ETH turns uncertain; a later page
        // (its own context) leaves after the mark and completes the census.
        let first_page = Cx {
            now: 0.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .order_read_epoch();
        engine.io.core.order_locks.fence(eth().as_deref());
        let last_page = engine.io.core.order_locks.token();
        release(&mut engine, last_page, Some(first_page));
        assert!(
            engine.io.core.order_locks.uncertain("ETHUSDT"),
            "the first page predates the mark"
        );
        // RED for the per-page token: the last page alone would release it.
        release(&mut engine, last_page, None);
        assert!(!engine.io.core.order_locks.uncertain("ETHUSDT"));
        // A census begun after the mark releases it.
        engine.io.core.order_locks.fence(eth().as_deref());
        let begun = engine.io.core.order_locks.token();
        release(&mut engine, begun, Some(begun));
        assert!(!engine.io.core.order_locks.uncertain("ETHUSDT"));
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn an_overflowing_reconcile_queue_never_cuts_a_wait_short() {
        let btc = || Some(vec!["BTCUSDT".to_owned()]);
        // 64 deferred entries with unequal waits, then one immediate entry.
        for immediate in [true, false] {
            let (mut engine, _) = start(Probe::default());
            for n in 0..64 {
                engine.io.queue_reconcile(btc(), 10_000. + f64::from(n));
            }
            engine
                .io
                .queue_reconcile(btc(), if immediate { 0. } else { 5_000. });
            engine.finish_event_scope(1.);
            assert!(
                engine.venue.reconciles.is_empty(),
                "no hook before the bound"
            );
            let (timer, at) = engine.reconcile_timer.unwrap();
            assert_eq!(at, 10_063., "waits for the latest merged deadline");
            engine.handle(
                at - 1.,
                Event::TimerFired {
                    timer: TimerId(timer.0 + 99),
                },
            );
            assert!(
                engine.venue.reconciles.is_empty(),
                "a stale timer is ignored"
            );
            engine.handle(at, Event::TimerFired { timer });
            assert_eq!(engine.venue.reconciles, vec![None], "exactly one full read");
            assert!(engine.reconcile_timer.is_none());
        }
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn an_uncertain_write_asks_the_venue_once_per_seal_after_any_rate_wait() {
        let place = |command, symbol: &str| Command::PlaceOrders {
            command,
            orders: vec![
                serde_json::from_str(&format!(
                    r#"{{"symbol":"{symbol}","type":"limit","side":"buy","amount":1,"price":1}}"#
                ))
                .unwrap(),
            ],
        };
        // Each uncertain seal asks again, even for an already-uncertain symbol.
        let (mut engine, _) = start(Probe::default());
        seal_uncertain(
            &mut engine,
            &place(7, "BTCUSDT"),
            6.,
            VenueError::new("lost"),
        );
        // A second placement on the uncertain symbol is now refused at entry; a
        // routed cancel there is still admitted and its uncertain seal asks again.
        seal_uncertain(
            &mut engine,
            &Command::CancelOrdersWithSymbols {
                command: 8,
                orders: vec![crate::model::CancelOrderRef {
                    id: "x".into(),
                    symbol: "BTCUSDT".into(),
                }],
                own_orders: false,
            },
            7.,
            VenueError::new("lost"),
        );
        let btc = Some(vec!["BTCUSDT".to_owned()]);
        assert_eq!(engine.venue.reconciles, vec![btc.clone(), btc]);
        assert!(!engine.venue.reconcile_custody);

        // Scope follows the sealed command: routed cancels are symbols,
        // unrouted IDs and an all-symbol cancel are full reads.
        for (lock, expected) in [
            (
                Command::CancelOrdersWithSymbols {
                    command: 9,
                    orders: vec![crate::model::CancelOrderRef {
                        id: "x".into(),
                        symbol: "ETHUSDT".into(),
                    }],
                    own_orders: false,
                },
                Some(vec!["ETHUSDT".to_owned()]),
            ),
            (
                Command::CancelOrders {
                    command: 9,
                    ids: vec!["unrouted".into()],
                },
                None,
            ),
            (
                Command::CancelSymbolOrders {
                    command: 9,
                    symbol: String::new(),
                },
                None,
            ),
        ] {
            let (mut engine, _) = start(Probe::default());
            seal_uncertain(&mut engine, &lock, 6., VenueError::new("lost"));
            assert_eq!(engine.venue.reconciles, vec![expected], "{lock:?}");
        }

        // A rate limit waits its Retry-After; a credential refusal the default.
        for (error, wait) in [
            (
                VenueError::new("slow down")
                    .kind(crate::ErrorKind::RateLimited)
                    .retry_after_ms(3_000.),
                3_000.,
            ),
            (
                VenueError::new("bad key").kind(crate::ErrorKind::AuthInvalid),
                crate::classify::DEFAULT_RATE_LIMIT_DEFERRAL_MS,
            ),
        ] {
            let (mut engine, _) = start(Probe::default());
            seal_uncertain(&mut engine, &place(7, "BTCUSDT"), 6., error);
            assert!(engine.venue.reconciles.is_empty(), "waits");
            let (timer, at) = engine.reconcile_timer.unwrap();
            assert_eq!(at, 6. + wait);
            engine.handle(
                at - 1.,
                Event::TimerFired {
                    timer: TimerId(timer.0 + 99),
                },
            );
            assert!(
                engine.venue.reconciles.is_empty(),
                "a stale timer is ignored"
            );
            engine.handle(at, Event::TimerFired { timer });
            assert_eq!(engine.venue.reconciles.len(), 1);
            assert!(engine.reconcile_timer.is_none());
        }

        // A duplicate (stale) seal of a finished command asks nothing more.
        let (mut engine, _) = start(Probe::default());
        seal_uncertain(
            &mut engine,
            &place(7, "BTCUSDT"),
            6.,
            VenueError::new("lost"),
        );
        Cx {
            now: 7.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .fail(7, "late duplicate");
        engine.finish_event_scope(7.);
        assert_eq!(engine.venue.reconciles.len(), 1);
    }

    #[test]
    fn oversize_released_response_seals_unknown_and_cannot_reopen_on_a_late_ack() {
        let (mut engine, _) = start(Probe::default());
        let (_, token, _) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        engine.claim_http(2., permit).unwrap();
        engine.handle(
            3.,
            Event::HttpStart {
                request: token.attempt().request,
                status: 200,
                headers: "",
            },
        );
        engine.handle(
            4.,
            Event::HttpChunk {
                request: token.attempt().request,
                data: &vec![b'x'; 256 * 1024 + 1],
            },
        );
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, error }) if error.outcome == Some(crate::Outcome::Unknown) && error.kind == Some(ErrorKind::Internal))).count(), 1);
        assert_eq!(engine.venue.responses, 0);
        assert!(engine.io.pending.is_empty());
        assert!(engine.io.core.managed_http.is_empty());
        engine.handle(
            5.,
            Event::HttpResponse {
                request: token.attempt().request,
                response: Response {
                    status: 200,
                    headers: "",
                    body: "ok",
                },
            },
        );
        assert_eq!(engine.venue.responses, 0);
        assert!(engine.venue.reconciliations.borrow().is_empty());
        assert!(
            engine
                .drain_actions()
                .all(|a| !matches!(a, Action::Notice(_)))
        );
    }
    fn response(engine: &mut Engine<Probe>, token: Preparation, at: f64) {
        engine.handle(
            at,
            Event::HttpResponse {
                request: token.attempt().request,
                response: Response {
                    status: 200,
                    headers: "",
                    body: "[1]",
                },
            },
        );
    }

    #[test]
    fn preclaim_responses_cannot_reach_streams_auth_or_reducers_and_post_reads_stay_reads() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            ..Probe::default()
        });
        let token = tokens[0];
        response(&mut engine, token, 1.);
        assert_eq!(engine.venue().responses, 0);
        assert_eq!(engine.venue().items, 0);
        let permit = bind(&mut engine, token, 2.);
        assert_eq!(engine.venue().receipts, 0);
        response(&mut engine, token, 3.);
        assert_eq!(engine.venue().responses, 0);
        #[cfg(feature = "order-locks")]
        let before = engine.io.core.order_locks.token();
        assert!(matches!(
            engine.claim_http(4., permit),
            Ok(Claim::Released(_))
        ));
        #[cfg(feature = "order-locks")]
        assert_eq!(engine.io.core.order_locks.token(), before);
        assert_eq!(engine.venue().receipts, 1);
        response(&mut engine, token, 5.);
        assert_eq!(engine.venue().responses, 1);
        assert_eq!(engine.venue().items, 1);
        response(&mut engine, token, 6.);
        assert_eq!(engine.venue().responses, 1);
        assert!(engine.io.pending.is_empty());
        assert!(engine.io.core.managed_http.is_empty());
    }

    #[test]
    fn final_claim_starts_gap_and_repeated_waits_consume_no_admission() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            ..Probe::default()
        });
        let first = bind(&mut engine, tokens[0], 20.);
        let second = bind(&mut engine, tokens[1], 30.);
        assert!(engine.venue().releases.is_empty());
        assert!(matches!(
            engine.claim_http(500., first),
            Ok(Claim::Released(_))
        ));
        for now in [500., 600., 949.] {
            assert_eq!(engine.claim_http(now, second), Ok(Claim::WaitUntil(950.)));
        }
        assert_eq!(engine.venue().releases.len(), 1);
        response(&mut engine, tokens[0], 501.);
        assert!(matches!(
            engine.claim_http(950., second),
            Ok(Claim::Released(_))
        ));
        assert_eq!(engine.venue().releases.len(), 2);
        assert_eq!(engine.claim_http(951., second), Err(Error::Revoked));
    }

    #[test]
    fn denial_and_typed_setup_failure_settle_once_without_response_failure_or_gap() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            deny: true,
            ..Probe::default()
        });
        let first = bind(&mut engine, tokens[0], 1.);
        assert_eq!(engine.claim_http(2., first), Err(Error::Revoked));
        assert_eq!(
            engine.venue().failures,
            [(Error::Revoked, Some(crate::Outcome::NotSent))]
        );
        engine.http_preparation_failed(3., tokens[0], Error::Invalid, VenueError::new("late"));
        assert_eq!(engine.venue().failures.len(), 1);
        engine.venue.deny = false;
        let second = bind(&mut engine, tokens[1], 3.);
        assert!(matches!(
            engine.claim_http(3., second),
            Ok(Claim::Released(_))
        ));
    }

    #[test]
    fn old_physical_timer_cannot_finish_a_new_attempt_with_the_same_logical_context() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            command: Some(7),
            ..Probe::default()
        });
        let old = tokens[0].attempt();
        let context = engine.io.pending.get(&old.request).unwrap().value.0.clone();
        let replacement = {
            let mut cx = Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            cx.request_managed(
                context.clone(),
                None,
                Method::Post,
                "https://venue.test/read".into(),
                None,
                Pending(context.clone()),
            )
            .unwrap()
        };
        engine.io.discard_managed(old.request);
        engine.drain_actions().for_each(drop);
        let mut cx = Cx {
            now: 2.,
            store: &mut engine.store,
            io: &mut engine.io,
        };
        assert_eq!(
            cx.fail_http_attempt(&context, old, "old timer"),
            Err(Error::Revoked)
        );
        assert!(cx.io.core.actions.is_empty());
        assert!(cx.io.core.managed_http.contains_key(&replacement));
        assert!(cx.io.core.request_contexts.validate(&context, 2.).is_ok());
        assert!(cx.io.core.http_delivery.is_none());
    }

    #[test]
    fn already_expired_readiness_settles_without_repreparation_or_signing() {
        for signed in [false, true] {
            let (mut engine, tokens) = start(Probe {
                count: 1,
                signed,
                ..Probe::default()
            });
            engine.http_prepared(
                10.,
                tokens[0],
                Prepared {
                    id: 1,
                    expires_at: Some(10.),
                },
            );
            let actions = engine.drain_actions().collect::<Vec<_>>();
            assert!(actions.iter().all(|action| !matches!(action, Action::Sign { .. }) &&
                !matches!(action, Action::ManagedHttp(action) if matches!(action.as_ref(),
                    HttpAction::Prepare { .. } | HttpAction::Bind { .. }))));
            assert_eq!(
                engine.venue().failures,
                [(Error::TimedOut, Some(crate::Outcome::NotSent))]
            );
            assert!(engine.venue().releases.is_empty());
            assert!(!engine.http_preparation_pending(tokens[0]));
        }
    }

    #[test]
    fn reprepare_keeps_exact_packet_and_cancels_before_issuing_its_replacement() {
        for signed in [false, true] {
            let (mut engine, tokens) = start(Probe {
                count: 1,
                signed,
                ..Probe::default()
            });
            let old = tokens[0];
            if signed {
                let (attempt, input) = work(&route(&mut engine, old, 1.));
                bound(&self::signed(&mut engine, 2., attempt, input));
            } else {
                bind(&mut engine, old, 1.);
            }
            let signing = engine.io.core.managed_http[&old.attempt().request].signing_attempt;
            engine.http_preparation_failed(100., old, Error::Stale, VenueError::new("expired"));
            let actions = engine.drain_actions().collect::<Vec<_>>();
            assert_eq!(actions.len(), 2);
            assert!(matches!(&actions[0], Action::ManagedHttp(action)
                if matches!(action.as_ref(), HttpAction::Cancel { preparation, signing: previous }
                    if *preparation == old && *previous == signing)));
            let Action::ManagedHttp(action) = &actions[1] else {
                panic!("replacement preparation follows cancellation");
            };
            let HttpAction::Prepare {
                preparation,
                request,
                ..
            } = action.as_ref()
            else {
                panic!("replacement remains unsigned until readiness");
            };
            assert_ne!(*preparation, old);
            assert_eq!(preparation.attempt().request, old.attempt().request);
            assert_eq!(request.id, old.attempt().request);
            assert_eq!(request.method, Method::Post);
            assert_eq!(request.url, "https://venue.test/read");
            assert_eq!(request.body.as_deref(), Some("{}"));
            assert!(request.headers.is_empty());
            assert!(request.signer_headers.is_empty());
            assert_eq!(request.timeout_ms, Some(900));
            assert!(!engine.http_preparation_pending(old));
            assert!(engine.http_preparation_pending(*preparation));
            assert!(engine.venue.failures.is_empty());
        }
    }

    #[test]
    fn stale_route_reprepares_without_extending_deadline_and_old_cleanup_cannot_win() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            ..Probe::default()
        });
        let old = tokens[0];
        let old_permit = bind(&mut engine, old, 1.);
        engine.http_preparation_failed(100., old, Error::Stale, VenueError::new("route expired"));
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, Action::ManagedHttp(action)
            if matches!(**action, HttpAction::Cancel {preparation, ..} if preparation == old)))
        );
        let replacement = actions
            .into_iter()
            .find_map(|action| match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } => {
                        assert_eq!(request.timeout_ms, Some(900));
                        Some(preparation)
                    }
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        assert_ne!(replacement, old);
        assert!(!engine.http_preparation_pending(old));
        assert!(engine.http_preparation_pending(replacement));
        engine.http_preparation_failed(101., old, Error::Invalid, VenueError::new("old failure"));
        let permit = bind(&mut engine, replacement, 102.);
        assert_eq!(engine.claim_http(103., old_permit), Err(Error::Revoked));
        assert!(matches!(
            engine.claim_http(104., permit),
            Ok(Claim::Released(_))
        ));
        assert!(engine.venue().failures.is_empty());
    }

    #[test]
    fn original_timer_bounds_lost_preparation_and_permit_callbacks() {
        for ready in [false, true] {
            let (mut engine, tokens) = start(Probe {
                count: 1,
                ..Probe::default()
            });
            let token = tokens[0];
            if ready {
                bind(&mut engine, token, 1.);
            }
            let timer = engine
                .io
                .core
                .managed_http
                .get(&token.attempt().request)
                .unwrap()
                .timer;
            engine.handle(1_000., Event::TimerFired { timer });
            assert_eq!(
                engine.venue().failures,
                [(Error::TimedOut, Some(crate::Outcome::NotSent))]
            );
            engine.handle(1_001., Event::TimerFired { timer });
            engine.http_prepared(
                1_001.,
                token,
                Prepared {
                    id: 9,
                    expires_at: None,
                },
            );
            response(&mut engine, token, 1_002.);
            assert_eq!(engine.venue().failures.len(), 1);
            assert_eq!(engine.venue().responses, 0);
            assert!(engine.io.pending.is_empty());
            assert!(engine.io.core.managed_http.is_empty());
        }
    }

    #[test]
    fn native_read_timeout_attributes_only_its_original_request_before_and_after_release() {
        for released in [false, true] {
            let (mut engine, tokens) = start(Probe {
                count: 2,
                report_read_failure: true,
                ..Probe::default()
            });
            let request = tokens[0].attempt().request;
            if released {
                let permit = bind(&mut engine, tokens[0], 1.);
                assert!(matches!(
                    engine.claim_http(2., permit),
                    Ok(Claim::Released(_))
                ));
            }
            let timer = engine.io.core.managed_http[&request].timer;
            engine.drain_actions().for_each(drop);
            engine.handle(1_000., Event::TimerFired { timer });
            let events: Vec<_> = engine
                .drain_actions()
                .filter_map(|action| match action {
                    Action::Notice(Notice::Event(event))
                        if event.code == log_code::REQUEST_FAILED =>
                    {
                        Some(event)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(events.len(), 1);
            assert!(
                events[0]
                    .fields
                    .contains(&("httpTimeoutRequest", request.0.to_string().into()))
            );
            assert!(!events[0].fields.contains(&(
                "httpTimeoutRequest",
                tokens[1].attempt().request.0.to_string().into()
            )));
            // Without a typed kind the host classifies "Request timed out" by text,
            // misses its `timeout` pattern and reports a read expiry as an unknown error.
            assert_eq!(
                events[0]
                    .fields
                    .iter()
                    .filter(|(key, _)| *key == "kind")
                    .collect::<Vec<_>>(),
                [&("kind", "timeout".into())],
                "released={released}"
            );
        }
    }

    #[test]
    fn released_write_timeout_report_stays_unclassified() {
        let (mut engine, _) = start(Probe {
            report_read_failure: true,
            ..Probe::default()
        });
        let (_, token, timer) = mutation(&mut engine, 7, 0.);
        let permit = bind(&mut engine, token, 1.);
        assert!(matches!(
            engine.claim_http(2., permit),
            Ok(Claim::Released(_))
        ));
        engine.drain_actions().for_each(drop);
        engine.handle(100., Event::TimerFired { timer });
        let events: Vec<_> = engine
            .drain_actions()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(event)) if event.code == log_code::REQUEST_FAILED => {
                    Some(event)
                }
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), 1);
        // A write whose outcome is unknown must stay visible, never a transient read.
        assert!(events[0].fields.iter().all(|(key, _)| *key != "kind"));
    }

    #[test]
    fn ordinary_network_failure_does_not_acquire_a_native_timeout_identity() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            report_read_failure: true,
            ..Probe::default()
        });
        let permit = bind(&mut engine, tokens[0], 1.);
        assert!(matches!(
            engine.claim_http(2., permit),
            Ok(Claim::Released(_))
        ));
        engine.drain_actions().for_each(drop);
        engine.handle(
            3.,
            Event::HttpFailed {
                request: tokens[0].attempt().request,
                error: "network disconnected",
            },
        );
        let events: Vec<_> = engine
            .drain_actions()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(event)) if event.code == log_code::REQUEST_FAILED => {
                    Some(event)
                }
                _ => None,
            })
            .collect();
        assert_eq!(events.len(), 1);
        assert!(
            events[0]
                .fields
                .iter()
                .all(|(key, _)| *key != "httpTimeoutRequest")
        );
    }

    #[test]
    fn duplicate_venue_command_preserves_the_live_managed_owner() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            command: Some(7),
            ..Probe::default()
        });
        engine.handle(
            1.,
            Event::Command(Command::Venue {
                command: 7,
                action: crate::VenueAction::FetchBalanceInfo,
            }),
        );
        let actions: Vec<_> = engine.drain_actions().collect();
        assert!(actions.iter().any(|action| matches!(action,
            Action::Notice(Notice::Event(event)) if event.code == crate::log::code::COMMAND_DUPLICATE)));
        assert!(!actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandDone { .. } | Notice::CommandFailed { .. })
        )));
        assert!(engine.http_preparation_pending(tokens[0]));
        assert_eq!(engine.io.pending.len(), 1);
    }

    #[test]
    fn command_completion_cancels_unreleased_children_without_a_second_result() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            command: Some(7),
            ..Probe::default()
        });
        let permit = bind(&mut engine, tokens[0], 1.);
        // Completion is an existing authority's operation, not a duplicate
        // wire command borrowing its numeric ID.
        let context = engine
            .io
            .core
            .managed_http
            .get(&tokens[0].attempt().request)
            .unwrap()
            .delivery()
            .context;
        Cx {
            now: 2.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .done_context(&context, "null".into())
        .unwrap();
        assert_eq!(engine.claim_http(3., permit), Err(Error::Revoked));
        assert!(!engine.http_preparation_pending(tokens[1]));
        assert!(engine.io.pending.is_empty());
        assert!(engine.io.core.managed_http.is_empty());
        assert!(engine.venue().failures.is_empty());
        let results = engine
            .drain_actions()
            .filter(|action| {
                matches!(
                    action,
                    Action::Notice(Notice::CommandDone { command: 7, .. })
                )
            })
            .count();
        assert_eq!(results, 1);
    }

    #[test]
    fn retirement_in_first_streamed_row_stops_same_chunk_and_cannot_resurrect_pending() {
        for fail in [false, true] {
            let (mut engine, tokens) = start(Probe {
                count: 1,
                command: Some(7),
                finish_in_item: Some(fail),
                ..Probe::default()
            });
            let permit = bind(&mut engine, tokens[0], 1.);
            assert!(matches!(
                engine.claim_http(2., permit),
                Ok(Claim::Released(_))
            ));
            engine.handle(
                3.,
                Event::HttpResponse {
                    request: tokens[0].attempt().request,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "[1,2]",
                    },
                },
            );
            assert_eq!(engine.venue().items, 1);
            assert_eq!(engine.venue().responses, 0);
            assert!(engine.io.pending.is_empty());
            assert!(engine.io.core.incoming.is_empty());
            assert!(engine.io.core.managed_http.is_empty());
            response(&mut engine, tokens[0], 4.);
            assert_eq!(engine.venue().items, 1);
            assert_eq!(engine.venue().responses, 0);
            let terminal = engine
                .drain_actions()
                .filter(|action| {
                    matches!(
                        action,
                        Action::Notice(
                            Notice::CommandDone { command: 7, .. }
                                | Notice::CommandFailed { command: 7, .. }
                        )
                    )
                })
                .count();
            assert_eq!(terminal, 1);
        }
    }

    #[test]
    fn managed_response_order_rejects_early_end_and_duplicate_start_without_losing_pending() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            ..Probe::default()
        });
        let token = tokens[0];
        let request = token.attempt().request;
        let permit = bind(&mut engine, token, 1.);
        assert!(matches!(
            engine.claim_http(2., permit),
            Ok(Claim::Released(_))
        ));
        engine.handle(3., Event::HttpEnd { request });
        assert!(
            engine.io.pending.contains_key(&request),
            "early end must not consume continuation"
        );
        assert!(engine.io.core.managed_http.contains_key(&request));
        engine.handle(
            4.,
            Event::HttpChunk {
                request,
                data: b"[99]",
            },
        );
        assert_eq!(engine.venue().items, 0);
        engine.handle(
            5.,
            Event::HttpStart {
                request,
                status: 200,
                headers: "first: yes",
            },
        );
        engine.handle(
            6.,
            Event::HttpChunk {
                request,
                data: b"[1,",
            },
        );
        assert_eq!(engine.venue().items, 1);
        engine.handle(
            7.,
            Event::HttpStart {
                request,
                status: 500,
                headers: "duplicate: no",
            },
        );
        engine.handle(
            8.,
            Event::HttpChunk {
                request,
                data: b"2]",
            },
        );
        assert_eq!(engine.venue().items, 2);
        engine.handle(9., Event::HttpEnd { request });
        assert_eq!(engine.venue().responses, 1);
        engine.handle(10., Event::HttpEnd { request });
        assert_eq!(engine.venue().responses, 1);
        assert!(engine.io.pending.is_empty());
        assert!(engine.io.core.managed_http.is_empty());
    }

    #[test]
    fn managed_mutation_requires_matching_credential_recipe_and_preserves_continuation() {
        for credential in [false, true] {
            let mut io = Io::<Pending>::default();
            let mut store = Store::default();
            let mut cx = Cx {
                now: 0.,
                io: &mut io,
                store: &mut store,
            };
            let context = cx
                .http_context(
                    Scope::Command(7),
                    Policy {
                        operation: Operation::Mutation,
                        credential: credential.then(|| crate::request_context::Credential {
                            slot: CredentialSlot::Primary,
                            reference: crate::signing::KeyRef("fixture".into()),
                        }),
                        timeout_ms: 1_000,
                        pacing: None,
                        retry: RetryPolicy::Never,
                    },
                )
                .unwrap();
            let result = if credential {
                cx.request_managed(
                    context.clone(),
                    None,
                    Method::Post,
                    "https://venue.test/write".into(),
                    None,
                    Pending(context.clone()),
                )
            } else {
                cx.request_signed_managed(
                    context.clone(),
                    None,
                    Method::Post,
                    "https://venue.test/write".into(),
                    None,
                    Box::new(Recipe),
                    Pending(context.clone()),
                )
            };
            assert!(
                matches!(result, Err((Pending(returned), Error::Invalid)) if returned == context)
            );
            assert!(cx.io.pending.is_empty());
            assert!(cx.io.core.managed_http.is_empty());
            assert!(cx.io.core.actions.is_empty());
            assert!(cx.io.core.timers.is_empty());
            assert!(cx.io.core.signing.next_work().is_none());
            cx.fail_context(&context, "recipe mismatch").unwrap();
            assert!(
                matches!(cx.io.core.actions.last(), Some(Action::Notice(Notice::CommandFailed { error, .. })) if error.outcome == Some(crate::Outcome::NotSent))
            );
        }
    }

    #[test]
    fn prepared_fixture_claims_signed_packets_and_preserves_progress_before_sibling_sends() {
        struct Immediate;
        impl crate::signing::Signer for Immediate {
            fn sign(&self, _: crate::signing::SignRequest) -> crate::signing::SignFuture {
                panic!("immediate fixture cannot park a provider");
            }
            fn immediate(&self) -> bool {
                true
            }
            fn sign_ready(
                &self,
                work: &crate::signing::SignRequest,
            ) -> Option<Result<crate::signing::SignResult, crate::signing::SignError>> {
                Some(Ok(crate::signing::SignResult::new(
                    vec![b"value".to_vec()],
                    work.receipt,
                )))
            }
        }
        // Already queued legacy signing must use the same supplied drain time,
        // rather than the last engine event's stale dispatch clock.
        {
            let mut engine = crate::test_support::seeded_engine(Probe::default());
            engine
                .set_signer(Some(std::sync::Arc::new(Immediate)))
                .unwrap();
            engine.start(0.);
            let mut cx = Cx {
                now: 0.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            let context = cx
                .http_context(
                    Scope::Background,
                    Policy {
                        operation: Operation::Read,
                        credential: None,
                        timeout_ms: 100,
                        pacing: None,
                        retry: RetryPolicy::Never,
                    },
                )
                .unwrap();
            let request = cx.request(
                Method::Get,
                "https://venue.test/read".into(),
                vec![],
                None,
                Pending(context),
            );
            cx.sign_http(request, Box::new(Recipe));
            let actions = crate::test_support::prepared_actions(&mut engine, 9.);
            assert!(
                actions
                    .iter()
                    .any(|a| matches!(a, Action::Http(http) if http.url.ends_with("stamp=9"))),
                "queued legacy signing must use the fixture drain clock"
            );
        }
        for deny in [false, true] {
            let mut engine = crate::test_support::seeded_engine(Probe {
                deny,
                ..Probe::default()
            });
            engine
                .set_signer(Some(std::sync::Arc::new(Immediate)))
                .unwrap();
            engine.start(0.);
            for command in [7, 8] {
                Cx {
                    now: 0.,
                    store: &mut engine.store,
                    io: &mut engine.io,
                }
                .command_progress(
                    command,
                    vec![crate::model::OrderIdentityReceipt {
                        symbol: "X".into(),
                        kind: crate::model::OrderIdentityKind::ClientOrderId,
                        identity: format!("intent-{command}"),
                    }],
                );
                queue_mutation(&mut engine, command, 0., true);
            }
            let actions = crate::test_support::prepared_actions(&mut engine, 1.);
            let released: Vec<_> = actions
                .iter()
                .enumerate()
                .filter_map(|(index, a)| match a {
                    Action::Http(http) => {
                        assert_eq!(
                            http.signer_headers,
                            [("x-credential".into(), "value".into())]
                        );
                        assert!(http.url.ends_with("stamp=1"));
                        Some(index)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(released.len(), if deny { 0 } else { 2 });
            assert!(
                actions
                    .iter()
                    .all(|a| !matches!(a, Action::ManagedHttp(_) | Action::Sign { .. }))
            );
            if !deny {
                let first = actions
                    .iter()
                    .position(|a| {
                        matches!(
                            a,
                            Action::Notice(Notice::CommandProgress { command: 7, .. })
                        )
                    })
                    .unwrap();
                let second = actions
                    .iter()
                    .position(|a| {
                        matches!(
                            a,
                            Action::Notice(Notice::CommandProgress { command: 8, .. })
                        )
                    })
                    .unwrap();
                assert!(first < released[0] && released[0] < second && second < released[1]);
                assert_eq!(engine.venue.receipts, 2);
            } else {
                assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { error, .. }) if error.outcome == Some(crate::Outcome::NotSent))).count(), 2);
                assert_eq!(engine.venue.releases.len(), 2);
                assert_eq!(engine.venue.receipts, 0);
            }
        }
    }

    #[test]
    fn default_venue_without_reconciliation_codec_cannot_release_a_managed_mutation() {
        // ProbeVenue deliberately does not override the trait capture hook.
        let venue = crate::test_support::ProbeVenue::new(Probe::default(), |_, cx| {
            let context = cx
                .http_context(
                    Scope::Command(7),
                    Policy {
                        operation: Operation::Mutation,
                        credential: None,
                        timeout_ms: 100,
                        pacing: None,
                        retry: RetryPolicy::Never,
                    },
                )
                .unwrap();
            cx.request_managed(
                context.clone(),
                None,
                Method::Post,
                "https://venue.test/write".into(),
                None,
                Pending(context),
            )
            .unwrap();
        });
        let mut engine = crate::test_support::seeded_engine(venue);
        engine.start(0.);
        let preparation = engine
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Prepare { preparation, .. } => Some(preparation),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        engine.http_prepared(
            1.,
            preparation,
            Prepared {
                id: 1,
                expires_at: None,
            },
        );
        let permit = engine
            .drain_actions()
            .find_map(|a| match a {
                Action::ManagedHttp(a) => match *a {
                    HttpAction::Bind { permit, .. } => Some(permit),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        assert_eq!(engine.claim_http(2., permit), Err(Error::Invalid));
        assert!(engine.io.pending.is_empty());
        assert!(engine.io.core.managed_http.is_empty());
        assert!(
            !engine
                .io
                .core
                .http_responses
                .contains(preparation.attempt().request)
        );
        assert!(
            engine
                .drain_actions()
                .all(|a| !matches!(a, Action::Http(_)))
        );
    }

    fn assert_managed_effect_fact(fact: EffectFact, may_publish: bool) {
        let (mut engine, _) = start(Probe {
            effect_fact: Some(fact),
            ..Probe::default()
        });
        let (_, first, _) = queue_mutation(&mut engine, 7, 0., true);
        let (attempt, input) = work(&route(&mut engine, first, 1.));
        let permit = bound(&signed(&mut engine, 2., attempt, input));
        assert!(matches!(
            engine.claim_http(3., permit),
            Ok(Claim::Released(_))
        ));
        engine.handle(
            4.,
            Event::HttpResponse {
                request: first.attempt().request,
                response: Response {
                    status: 200,
                    headers: "",
                    body: "native fixture",
                },
            },
        );
        assert_eq!(engine.venue.responses, 1);
        assert_eq!(
            engine.venue.native_effects,
            usize::from(may_publish),
            "{fact:?}"
        );
        assert_eq!(engine.store.hedged(), may_publish, "{fact:?}");
        assert_eq!(
            engine.venue.housekeeping_checks,
            usize::from(!matches!(fact, EffectFact::Missing | EffectFact::Overflow)),
            "{fact:?}"
        );
        let completions = engine
            .drain_actions()
            .filter(|a| {
                matches!(
                    a,
                    Action::Notice(Notice::CommandDone { .. } | Notice::CommandFailed { .. })
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(completions.len(), 1);
        if matches!(fact, EffectFact::PartialUnknown) {
            assert!(
                matches!(&completions[0], Action::Notice(Notice::CommandFailed { error, .. })
                if error.outcome == Some(crate::Outcome::Unknown))
            );
        }
    }
    #[test]
    fn postfact_publication_rejects_absent_refused_and_unproven_native_facts() {
        for fact in [
            EffectFact::Missing,
            EffectFact::Rejected,
            EffectFact::Failed,
        ] {
            assert_managed_effect_fact(fact, false);
        }
    }
    #[test]
    fn postfact_publication_rejects_native_identity_overflow_before_effects() {
        assert_managed_effect_fact(EffectFact::Overflow, false);
    }
    #[test]
    fn postfact_publication_accepts_recorded_known_effects_even_without_native_ids() {
        for fact in [
            EffectFact::Accepted,
            EffectFact::KnownPartial,
            EffectFact::PartialUnknown,
        ] {
            assert_managed_effect_fact(fact, true);
        }
    }

    #[test]
    fn native_unproven_fact_uses_real_managed_handoff_and_finishes_once_without_effects() {
        let (mut engine, _) = start(Probe {
            native_unproven: true,
            ..Probe::default()
        });
        let (_, first, _) = queue_mutation(&mut engine, 7, 0., true);
        // This is a financial write, not a tagged private account read. Native
        // auth-looking evidence must not invent an account-read observation.
        assert!(engine.io.pending[&first.attempt().request].auth.is_none());
        let (attempt, input) = work(&route(&mut engine, first, 1.));
        let permit = bound(&signed(&mut engine, 2., attempt, input));
        assert!(matches!(
            engine.claim_http(3., permit),
            Ok(Claim::Released(_))
        ));
        for at in [4., 5.] {
            engine.handle(
                at,
                Event::HttpResponse {
                    request: first.attempt().request,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "malformed-native-proof",
                    },
                },
            );
        }
        assert_eq!(engine.venue.responses, 1);
        assert_eq!(engine.venue.receipts, 1);
        assert_eq!(engine.venue.auth_observations.get(), 0);
        assert_eq!(engine.health().auth_failures, 0);
        assert!(engine.store.orders().is_empty());
        let failures = engine
            .drain_actions()
            .filter_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
                Action::Notice(Notice::CommandDone { .. }) => {
                    panic!("unproven native proof cannot succeed")
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 1);
        let error = &failures[0];
        assert_eq!(error.kind, Some(ErrorKind::Internal));
        assert_eq!(error.outcome, Some(crate::Outcome::Unknown));
        assert_eq!(error.venue_code.as_deref(), Some("10004"));
        assert_eq!(error.partial.as_ref().unwrap().order_ids, ["evidence-only"]);
    }

    #[test]
    fn released_native_refusal_then_retry_preparation_failure_is_unknown_not_not_sent() {
        for provider in [false, true] {
            let (mut engine, _) = start(Probe {
                retry_refusal: true,
                ..Probe::default()
            });
            let (_, first, _) = queue_mutation(&mut engine, 7, 0., true);
            let (attempt, input) = work(&route(&mut engine, first, 1.));
            let permit = bound(&signed(&mut engine, 2., attempt, input));
            assert!(matches!(
                engine.claim_http(3., permit),
                Ok(Claim::Released(_))
            ));
            engine.handle(
                4.,
                Event::HttpResponse {
                    request: first.attempt().request,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "native10002",
                    },
                },
            );
            let actions = engine.drain_actions().collect::<Vec<_>>();
            assert!(actions.iter().all(|a| !matches!(
                a,
                Action::Notice(Notice::CommandDone { .. } | Notice::CommandFailed { .. })
            )));
            let retry = actions
                .iter()
                .find_map(|a| match a {
                    Action::ManagedHttp(a) => match a.as_ref() {
                        HttpAction::Prepare { preparation, .. } => Some(*preparation),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("native refusal staged retry");
            assert_ne!(retry.attempt(), first.attempt());
            if provider {
                let (attempt, _) = work(&route(&mut engine, retry, 5.));
                engine.handle(
                    6.,
                    Event::Signed {
                        attempt,
                        result: Err(crate::signing::SignError::Refused),
                    },
                );
            } else {
                engine.http_preparation_failed(
                    5.,
                    retry,
                    Error::State,
                    VenueError::new("network lost; error sign"),
                );
            }
            let actions = engine.drain_actions().collect::<Vec<_>>();
            assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, error }) if error.outcome == Some(crate::Outcome::Unknown))).count(), 1);
            assert_eq!(engine.venue.releases.len(), 1);
            assert!(engine.io.core.managed_http.is_empty());
            assert!(engine.io.pending.is_empty());
        }
    }

    #[test]
    fn parked_mutation_provider_refusal_or_deadline_seals_not_sent_once_and_late_success_is_inert()
    {
        for timeout in [false, true] {
            let (mut engine, _) = start(Probe::default());
            let (_, token, timer) = queue_mutation(&mut engine, 7, 0., true);
            let (attempt, input) = work(&route(&mut engine, token, 1.));
            assert!(engine.venue.releases.is_empty());
            if timeout {
                engine.handle(100., Event::TimerFired { timer });
            } else {
                engine.handle(
                    2.,
                    Event::Signed {
                        attempt,
                        result: Err(crate::signing::SignError::Refused),
                    },
                );
            }
            let actions = engine.drain_actions().collect::<Vec<_>>();
            assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 7, error }) if error.outcome == Some(crate::Outcome::NotSent))).count(), 1);
            assert!(actions.iter().all(|a| !matches!(a, Action::Http(_)) && !matches!(a, Action::ManagedHttp(a) if matches!(a.as_ref(), HttpAction::Bind { .. }))));
            assert!(engine.io.pending.is_empty());
            assert!(engine.io.core.managed_http.is_empty());
            assert!(!engine.signing_pending(attempt));
            assert!(engine.venue.releases.is_empty());
            assert_eq!(engine.venue.receipts, 0);
            let late = signed(&mut engine, 101., attempt, input);
            assert!(late.iter().all(|a| !matches!(
                a,
                Action::Http(_)
                    | Action::ManagedHttp(_)
                    | Action::Notice(Notice::CommandFailed { .. } | Notice::CommandDone { .. })
            )));
            assert_eq!(engine.venue.receipts, 0);
        }
    }

    /// Release `token` at `at` (bound and claimed), as the host would.
    #[cfg(feature = "order-locks")]
    fn release(engine: &mut Engine<Probe>, token: Preparation, at: f64) {
        let permit = bind(engine, token, at);
        engine.claim_http(at, permit).unwrap();
    }

    #[cfg(feature = "order-locks")]
    fn fenced(engine: &mut Engine<Probe>) {
        engine.io.core.order_locks.fence(Some(&["BTCUSDT".into()]));
    }

    /// A logical read's rows are as old as its earliest released leg: the
    /// cover is that leg's send, not the leg that answered.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_read_cover_is_its_earliest_released_legs_send() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            legs: true,
            commit_reads: true,
            ..Probe::default()
        });
        release(&mut engine, tokens[0], 1.);
        release(&mut engine, tokens[1], 500.);
        response(&mut engine, tokens[1], 501.);
        assert_eq!(engine.store.account_read_cover(), Some(1.));
    }

    /// codex-hcmq3f (#3004): a read response that committed nothing leaves no
    /// authority behind; a later command cannot commit with its mark.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_read_mark_authorizes_a_commit_only_inside_its_own_response() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            ..Probe::default()
        });
        release(&mut engine, tokens[0], 1.);
        response(&mut engine, tokens[0], 2.);
        engine.handle(
            3.,
            Event::Command(Command::FetchLeverage {
                command: 4,
                symbol: "BTCUSDT".into(),
            }),
        );
        assert_eq!(engine.venue.command_commits, [false]);
        assert_eq!(engine.store.account_read_cover(), None);
    }

    /// codex-hcmq3f (#3004): a command before any read has no mark to borrow.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_command_before_any_read_cannot_commit_one() {
        let (mut engine, _) = start(Probe::default());
        engine.handle(
            1.,
            Event::Command(Command::FetchLeverage {
                command: 78,
                symbol: "BTC".into(),
            }),
        );
        assert_eq!(engine.venue.command_commits, [false]);
        assert_eq!(engine.store.account_read_cover(), None);
    }

    /// One logical order read spans several physical attempts (pages, coins);
    /// a fence raised after its first page was released is not cleared by rows
    /// the venue read before it.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_logical_read_counts_only_from_its_earliest_released_leg() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            legs: true,
            reconcile_reads: true,
            ..Probe::default()
        });
        release(&mut engine, tokens[0], 1.);
        fenced(&mut engine);
        release(&mut engine, tokens[1], 500.);
        response(&mut engine, tokens[1], 501.);
        assert_eq!(engine.venue.responses, 1);
        assert!(
            engine.io.core.order_locks.uncertain("BTCUSDT"),
            "the first page predates the fence"
        );
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn a_commands_read_legs_count_from_its_earliest_leg() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            command: Some(7),
            legs: true,
            reconcile_reads: true,
            ..Probe::default()
        });
        release(&mut engine, tokens[0], 1.);
        fenced(&mut engine);
        release(&mut engine, tokens[1], 500.);
        response(&mut engine, tokens[1], 501.);
        assert_eq!(engine.venue.responses, 1);
        assert!(engine.io.core.order_locks.uncertain("BTCUSDT"));
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn a_logical_read_released_wholly_after_the_fence_clears_it() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            legs: true,
            reconcile_reads: true,
            ..Probe::default()
        });
        fenced(&mut engine);
        release(&mut engine, tokens[0], 1.);
        release(&mut engine, tokens[1], 500.);
        response(&mut engine, tokens[1], 501.);
        assert!(!engine.io.core.order_locks.uncertain("BTCUSDT"));
    }

    /// Separate owners are separate logical reads: a stale owner, retired or
    /// not, never lowers another owner's freshness.
    #[cfg(feature = "order-locks")]
    #[test]
    fn an_earlier_owners_read_mark_never_reaches_another_owner() {
        let (mut engine, tokens) = start(Probe {
            count: 2,
            reconcile_reads: true,
            ..Probe::default()
        });
        release(&mut engine, tokens[0], 1.);
        response(&mut engine, tokens[0], 2.);
        fenced(&mut engine);
        release(&mut engine, tokens[1], 500.);
        response(&mut engine, tokens[1], 501.);
        assert_eq!(engine.venue.responses, 2);
        assert!(!engine.io.core.order_locks.uncertain("BTCUSDT"));
    }

    /// A write released under the reading command takes no read mark.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_mutation_leg_never_marks_its_owners_read() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            command: Some(7),
            reconcile_reads: true,
            ..Probe::default()
        });
        let (_, write, _) = mutation(&mut engine, 7, 0.);
        release(&mut engine, write, 1.);
        fenced(&mut engine);
        release(&mut engine, tokens[0], 500.);
        response(&mut engine, tokens[0], 501.);
        assert!(!engine.io.core.order_locks.uncertain("BTCUSDT"));
    }

    /// Marks live only as long as their owner's contexts; the registry's own
    /// pruning bounds them.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_read_mark_is_dropped_with_its_owners_last_context() {
        let (mut engine, tokens) = start(Probe {
            count: 1,
            ..Probe::default()
        });
        release(&mut engine, tokens[0], 1.);
        response(&mut engine, tokens[0], 2.);
        assert_eq!(engine.io.core.request_contexts.read_mark_count(), 1);
        Cx {
            now: 5_000.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .http_context(
            Scope::Background,
            Policy {
                operation: Operation::Read,
                credential: None,
                timeout_ms: 1_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        )
        .unwrap();
        assert_eq!(engine.io.core.request_contexts.read_mark_count(), 0);
    }
    #[cfg(feature = "dispatch-nonce")]
    #[test]
    fn captured_nonce_denial_refuses_injected_retained_authority_before_admission() {
        use crate::credential_selection::{CredentialRole, SlotPolicy, Slots};
        use crate::signing::{Identity, KeyRef};
        let (mut engine, tokens) = start(Probe {
            count: 1,
            signed: true,
            ..Probe::default()
        });
        let (attempt, input) = work(&route(&mut engine, tokens[0], 1.));
        let permit = bound(&signed(&mut engine, 2., attempt, input));
        let slots = Slots::new(
            Some(
                Identity::new(KeyRef("fixture".into()), Some(KeyRef("fixture".into())))
                    .with_stable_id(Some("nonce-capability/injected-capture".into())),
            ),
            None,
            SlotPolicy::default(),
        );
        let (_, _, claim) = slots
            .select_with_nonce(CredentialRole::Read { scope: None }, &crate::nonce::KRAKEN)
            .unwrap();
        let authority = claim.authority();
        let earlier = authority.reserve(2., 2.).unwrap();
        let later = authority.reserve(2., 2.).unwrap();
        let recipe = engine
            .io
            .core
            .managed_http
            .get_mut(&permit.attempt().request)
            .unwrap()
            .recipe
            .as_mut()
            .unwrap();
        recipe.install_test_nonce_claim(authority);
        recipe.nonce = Some(later);
        engine.io.core.nonce_enabled = false;
        engine.http_release = crate::HttpRelease::NonceUnscheduled(|probe, _, _| {
            probe
                .auth_observations
                .set(probe.auth_observations.get() + 1);
            Ok(())
        });
        assert!(Probe::dispatch_nonce());
        assert_eq!(engine.claim_http(3., permit), Err(Error::State));
        assert_eq!(engine.venue.auth_observations.get(), 0);
        assert_eq!(engine.venue.receipts, 0);
        assert_eq!(
            engine.venue.failures,
            [(Error::State, Some(crate::Outcome::NotSent))]
        );
        assert_eq!(
            engine.venue.failure_messages,
            ["HTTP nonce capability is unavailable"]
        );
        assert!(
            earlier.fresh().unwrap(),
            "the refused retained nonce must not advance the released floor"
        );
    }
    #[cfg(feature = "dispatch-nonce")]
    #[test]
    fn store_release_veto_unwinds_nonce_custody_without_advancing_floor() {
        use crate::credential_selection::{CredentialRole, SlotPolicy, Slots};
        use crate::signing::{Identity, KeyRef};
        let identity = Identity::new(KeyRef("fixture".into()), Some(KeyRef("fixture".into())))
            .with_stable_id(Some("nonce-release-veto".into()));
        let mut engine = crate::test_support::seeded_engine(Probe {
            count: 1,
            signed: true,
            store_veto: true,
            ..Probe::default()
        });
        engine
            .set_identities(crate::signing::Identities {
                primary: Some(identity),
                secondary: None,
            })
            .unwrap();
        engine.start(0.);
        let tokens = engine
            .drain_actions()
            .filter_map(|action| match action {
                Action::ManagedHttp(action) => match *action {
                    HttpAction::Prepare { preparation, .. } => Some(preparation),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        let (attempt, input) = work(&route(&mut engine, tokens[0], 1.));
        let permit = bound(&signed(&mut engine, 2., attempt, input));
        let slots = Slots::new(
            engine.identities().primary.clone(),
            None,
            SlotPolicy::default(),
        );
        let (_, _, claim) = slots
            .select_with_nonce(CredentialRole::Read { scope: None }, &crate::nonce::KRAKEN)
            .unwrap();
        let authority = claim.authority();
        let earlier = authority.reserve(2., 2.).unwrap();
        let later = authority.reserve(2., 2.).unwrap();
        let recipe = engine
            .io
            .core
            .managed_http
            .get_mut(&permit.attempt().request)
            .unwrap()
            .recipe
            .as_mut()
            .unwrap();
        recipe.install_test_nonce_claim(authority);
        recipe.nonce = Some(later);
        engine.io.core.nonce_enabled = true;
        engine.store.upsert_order(fixture_order("veto"));
        engine.http_release = crate::HttpRelease::NonceUnscheduled(|probe, _, _| {
            probe
                .auth_observations
                .set(probe.auth_observations.get() + 1);
            Ok(())
        });
        assert!(Probe::dispatch_nonce());
        assert_eq!(engine.claim_http(3., permit), Err(Error::Revoked));
        assert_eq!(engine.venue.auth_observations.get(), 0);
        assert_eq!(engine.venue.receipts, 0);
        assert_eq!(
            engine.venue.failures,
            [(Error::Revoked, Some(crate::Outcome::NotSent))]
        );
        assert_eq!(
            engine.venue.failure_messages,
            ["current Store refuses this write"]
        );
        assert!(engine.io.core.managed_http.is_empty());
        assert!(engine.io.pending.is_empty());
        assert!(
            earlier.fresh().unwrap(),
            "the refused retained nonce must not advance the released floor"
        );
    }
}

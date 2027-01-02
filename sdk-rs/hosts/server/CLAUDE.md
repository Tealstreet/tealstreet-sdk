# Hosted exchange server

Resident Auto SL waits for a loaded, current order list before planning, writing or
releasing an unresolved stop hold based on order evidence, but only on a venue that declares
`Venue::reports_unreadable_orders` (OKX, Phemex): every order keeping its list stale is told
there. Elsewhere the resident keeps its pre-TEAL-935 gate (a loaded list), since a stale list
could hold it silently. A list stale only for named symbols (`orders_stale_symbols`, TEAL-992) pauses
those symbols alone; ask `OrderCoverage::covers_symbol` for one symbol and `covers` for the account.
A wait's start and end (with
its duration) are journal lines, at most one start a minute; a wait begun within that minute is
logged once it is over. A wait lasting a minute while the resident writes sends `risk.autoStop.paused`
(`ordersUnconfirmed`) once per maintained side, marked on that side's held-record entry, and the
first resident (it or a successor) writing on a current list sends each marked side
`risk.autoStop.resumed`; Auto SL off or another final exit ends the pause without one. Contract: `DESIGN.md` "Resident Auto SL". A frame that restores order
freshness wakes a waiting resident even when the orders table has identical rows (TEAL-935).
Native admission checks the resident's projected order view (`OrderView`: order revision plus
the store's freshness generation, which every gap advances) and live freshness in the same actor
turn as dispatch. A hold release needs that view unchanged on the port after the native read. When freshness drops during an await, the resident records the
write's outcome and stops planning until the next covering frame.
A matching native order read confirms each hold that was ready to release before that read.
Outstanding `orders.unreadable` notices are engine state (`Engine::unreadable_order_events`): the
native host replays them to every client that joins after they were told, right after its
snapshot, so a client that was away still learns which orders hold Auto SL. `orders.readable`
clears one; a client rebuilds its set from a join's replay.

A notice in `Engine::standing_notices` (a resting stop too small, TEAL-1424) is replayed to every client that joins
while its cause stands, until one client proves it: the session pings right after it, and the Pong ends the replay
(`AccountHandle::notice_heard`). What a socket was told lives in its `out::Delivery`, across snapshots, so no socket is
told twice. A suspended phone's open socket is no proof, and the algo host never counts as a listener.

Read the repository root `AGENTS.md` and this directory's `DESIGN.md` before
changing server behavior. Validate scoped Rust changes with
`cargo test -p safe-cex-exchange-server` and
`cargo clippy -p safe-cex-exchange-server --all-targets` from `sdk-rs/`.

## Token issuers

The key that verified a token decides its user's namespace (`fs:` for Flowstack), never
a claim, and `auth::is_flowstack_user` is the only test for it. Contract: `DESIGN.md`
Authentication.

## Partner session addresses

The heartbeat reply's `openAddresses` (`src/accounts/partner_accounts.rs`, TEAL-1244) lists the
Hyperliquid accounts a partner session has open. It is observation only: never let a session,
trading or lease decision wait for it or read it, and never put a user id beside it or log an
address. Contract: `DESIGN.md` "Open addresses of partner sessions".

## Builder-fee exemption

`builderFeeExempt` comes only from the verified proxy-token claim, per building session,
never from init fields or the fingerprint. Contract and shared-account semantics:
`DESIGN.md` Authentication.

## Diagnostic formatting

Native journal text, order-audit error text, hosted notices and Sentry use the
shared `safe_cex_engine::diagnostic` copy policy. Apply it before clipping.
Credential-bearing envelopes, route plans, responses and events have closed
Debug forms. The server panic hook emits only code location, including when
Sentry is disabled. Preserve the existing signer request-ID hash role.

## Bybit acknowledgement audit

Order audits decode the native legacy error wrapper before their unchanged
160-character message cap, including algo dispatch failures. The closed
`bybitBatchAcknowledgement` field retains list shapes/counts and at most eight
child summaries, plus at most eight bounded native IDs as reconciliation evidence.
It accepts only the native diagnostic grammar, never arbitrary JSON metadata,
client echoes or raw responses. This journal field changes no outcome, algo
ownership, retry or resend authority; it is not forwarded to Sentry.

## Order audit stage timings

Session command audit lines carry `stages_us` (µs offsets for received, admitted,
queued, sent, responded, decided, replied); `/health` `typedOutcomes` counts settled and
unknown typed receipts, and algo dispatches apart from unknown (TEAL-1265). Contract and the `scripts/audit-latency.sh` report are in
`DESIGN.md` under "Order audit stage timings". The audit line is written after the
reply is handed to the socket, so `replied` is real; keep that order. Add only
numeric stages here, never identifiers, and never estimate a stage not observed.

## History reply completeness

On venues with partial-result history contracts, a native later-page request-budget
refusal keeps accepted rows and adds the closed `requestBudgetRefused` fact. Hosted
completeness retains `rateLimited/notSent`. Strict-rejection venues such as BingX
return the typed failure without rows; first-page refusals also fail typed.

Command-owned `history.incomplete` notices retain a closed reason and optional
later-page failure record in that command's pending reply. Successful hosted
history rows carry it in `data.completeness`; unknown metadata falls back to the
positive incomplete marker. No venue text or response values enter this record.
Native floating-point and integer JSON command IDs must both name an exact u32;
malformed or unrelated owners cannot mark another reply or become command zero.
Replacement assertions clear previous failure detail. Read results, rejection,
paging, retries, deadlines and write behavior retain their existing contracts.

## Account stop reasons

The additive `account stopped` reason contract is documented in
`../../README.md` under Hosted account stop diagnostics. Keep the wire reason
closed and kebab-case, and derive it from the native handle's first disposal
cause before cleanup. Missing/unclassified causes are `unknown`; only the
existing actor-cause plus active-drain guard permits `moving`. This metadata
must not affect resume grace, ownership, signing, retries or teardown.

## Connection-local public pacing

The optional `publishIntervalMs` init field and `set-publish-interval` account op
are documented in `DESIGN.md` under Connection-local publication interval.
Keep cadence in the socket/account pump, never in shared engine identity or
configuration. Private financial sections and outcomes bypass the public coalescer.

The optional `activeTickerSymbols` init field and `set-active-ticker-symbols` op
(AGT-107) select this connection's ticker rows the same way; see DESIGN.md under
Connection-local ticker selection. A selected table renumbers rows, so every
selection change must re-send a full `TICKERS`, never deltas against old rows.

`builderFeeBps` and `set-builder-fee` (TEAL-758) are account-wide, not connection-local: keep
them out of `engine_options`, or two devices that read the rate at different times would
rebuild each other's account. See DESIGN.md under The trader's own builder rate.

Selections also retain every non-flat position and nonterminal order on the
server, independently of the client's list. A changed live financial reference set
publishes its catalogue and old/new ticker union before private rows, then drops
old references afterward. Private sections keep their source bytes and order;
ordinary financial changes with the same references keep public pacing. Unknown
financial revisions cannot prove a selection and use existing snapshot recovery.

## Sentry owner identity

The native Sentry allowlist and captured authentication-subject contract live in
`DESIGN.md` under native error capture. Diagnostic ownership is separate from
journal labels and never supplies account or IO authority. Only the trusted
report capture supplies identity; event extras and SDK scopes are untrusted.

## Transport failure grouping

Native transport reports group in Sentry by kind + route mode (or socket host) +
closed `cause`, never by venue host, URL or error text; see DESIGN.md under native
error capture. A new transport error wording falls into `other` until
`safe_cex_native::transport::{request_cause, open_cause}` names it: add a class
there, never error text to the fingerprint. Only `proxy_auth` is an error level.

## Router lease-fence diagnostics

Authenticated lease heartbeats reserve one fresh renewal per active user every
ten monotonic seconds. Extra heartbeats have per-user and shared budgets; see
`DESIGN.md` under Router ownership lease and self-fencing. Keep budget state in
the bounded lease records, and never let shared exhaustion spend a reservation.
Validate a whole batch before admission; mixed batches retain independently
admitted users and exact `accepted`/`untracked` counts. Epoch, expiry, generation,
grace and boot-bound ACK rules remain unchanged.

Router lease fences snapshot `Running::jobs()` before disposal. The journal
includes `running_jobs`, `paused_jobs` and `pending_work`. Only a positive running
algo count logs error and sends `router_lease.fenced` to Sentry with the fixed
summary “router lease fenced; running algos stopped on this box”. Zero running
algos logs info with “router lease fenced; no running algos on this box”, including
paused-only or pending-only work; info remains journal-only. Only unsigned numeric
counts are allowed for that event; job IDs, labels and payloads stay excluded. Lease retirement,
account disposal and algo stop/pause behavior are unchanged.

## Public topic diagnostics

`POST /admin/public-topics` accepts an empty body or `{}` (1024-byte limit).
It uses the same on-box peer guard and forwarded-header refusal as
`/admin/router-lease/summary`, returns `Cache-Control: no-store`, and adds no CORS.
The response is `{ "venues": { "<venue>": { "book": B, "candles": C,
"other": N, "total": T, "peakTotal": P, "peakAt": ms } }, "checkedAt": ms }`.

Only public-only engines are observed; private account engines are excluded.
The observer API, state and callbacks compile only on native targets; wasm
retains its original engine layout and code.
Counts aggregate all live public-only engines for a venue, including multiple
engines if present. Managed topics count at final subscription frame handoff,
not when desired or queued; legacy topics count at native transport handoff.
These measure released subscriptions, not exchange acknowledgements. Unsubscribe,
socket retirement and engine teardown remove current counts. Per-venue peaks
and their wall-clock millisecond timestamps survive engine replacement until
process exit. Venues without an engine are omitted.

For Hyperliquid and Hyperliquid spot, `book` counts distinct coin identifiers
across l2Book/bbo/precision tiers; `candles` counts distinct coin/interval pairs.
`total` counts every upstream topic, so it need not equal `book + candles + other`.
Other venues report their actual topics in `other` without inferring categories.
REST requests and polling candles are not upstream socket subscriptions.

One server-owned, self-rescheduling task emits a single INFO journal line every
60 seconds: `public topics over 60s: <venue> book=B candles=C other=N total=T
peak=P peakAt=ms; ...`. It stops on shutdown and does not catch up missed intervals.
Both the route and log are counts-only: never add user IDs, account names, topic
keys, symbol lists, request payloads, credentials, or per-user breakdowns.

## Accounts nobody has open

Most accounts have no page open, only the algo host as a listener (`Hearing::Never`). For those the
native host builds the sections made for pages (displayed positions, risk, algo rows) once a second
instead of with every frame, and the algo host gets the plain engine frame, which carries the fills.
Never skip them for good: the unrealized PnL windows take one sample a second, and a TWAP keeps the
market it last saw. A page that joins catches up first, so its snapshot is the same as if it had
listened all along (TEAL-1575).

## DELEGATED construction

DELEGATED is available on every venue admitted by the shared hosted server gate,
just like COSIGNED. One runtime `DELEGATED` flag provides the kill switch and
per-user pin; `DELEGATED_BYBIT` is only a compatibility alias. Bybit was the first
test account, not an admission boundary. Mobile is DELEGATED-only; DELEGATED
clients have no WASM engine/local signer and send every write as a typed v1
action over the existing hosted WebSocket.

Authenticated admissions and socket commands recheck the token expiry captured
by `auth::Verifier`, shared by COSIGNED and DELEGATED. Init, re-init, resume,
verification completion and deferred startup dispatch do not extend that expiry.
The existing socket close remains at expiry plus `TOKEN_GRACE` (30 seconds);
the grace permits reconnection, not new admissions or commands. Expiry belongs
to the requesting socket and never fences another holder's account transport.

Typed action guards retain that socket expiry through actor queues/store awaits,
EXEC continuations and native command dispatch, alongside registration and age.
Already accepted chaser/TWAP jobs retain their existing account lifetime.

The trusted `Registry::obtain_delegated` entry point consumes an already-verified
handover pair. DELEGATED and COSIGNED share hosted eligibility: a supported
`remoteSigning` policy and a configured server origin, with the existing
unhosted refusal preserved. There is no separate DELEGATED venue allowlist or
`delegated.enabled` declaration. The account retains the existing LocalSigner provider,
passes opaque refs to the engine and creates no remote signer link. Trusted
construction also retains original typed identity facts bound to the same provider,
venue and serialized refs; JSON must never restore ScalarOnly credential absence.
Public mode is recorded explicitly. Unproved/trusted construction still refuses cross-mode
attachment. Socket joins first prove their own credentials: COSIGNED can attach
to a DELEGATED resident without downgrading it, unless its init carries
`releaseDelegated: true` (an explicit Cosigned choice; the newest explicit mode
choice wins, Sam 2026-11-15). Only after that join's possession proof does
`release_delegated` revoke the resident key, stop its algos with the audited
reason "Cosigned was selected" (`Disposal::ModeReleased`) and rebuild the account
as COSIGNED for the joining socket; resting venue orders stay. A release from a
stale account is refused, and `stop` never revokes a resident a successor shares.
Every live holder hears the algo finals; every other confirmed DELEGATED
registration (never a COSIGNED one) gets a permanent `mode_released` refusal tagged
with its own instanceId.
The release also bars the account itself (`delegated_bars`, keyed by `(user,
registry_name)`, so owner + venue scope + key id, never a client instanceId) for
`DELEGATED_RETENTION`: parked, retained and offline devices are refused with
`mode_released` when they return, and no new client instance slips past. The bar is
inserted under the `accounts` lock in the same step as the currency check and the
release's own is-it-DELEGATED decision. Every DELEGATED publish checks it under that
lock, and an in-place upgrade runs `upgrade_proven` itself under it (after checking the
account is still the current map entry, so a claim cannot lift its bar by upgrading a
just-replaced account), so a racing
Delegated join either makes the release stale or is refused. Only an init carrying
`claimDelegated` (an explicit Delegated choice) lifts it, and only the bar its
`ProbePermit` saw when the init ARRIVED (snapshotted in `probe_permit`, before the
proof's awaits): a release during the proof is the newer choice and wins. The bar is
removed only once the DELEGATED mode is established; a claim whose upgrade fails
(`Busy`) leaves it. A bar met after the proof is answered `mode_released`
(`ProbeRefusal::RELEASED`), never a generic transient refusal. The release removes the
account from `accounts` in the same locked step, so no join attaches to it unnoticed,
and records the TWAP ids it stopped (`ReleasedTwaps`): the algo host drops a restore of
one and answers `twap:complete`, so no device restarts it under Cosigned. The release's
snapshot misses a TWAP queued ahead of its `Dispose`, so it also marks `Running` and the
host records its final `active_twaps` when it reads that `Dispose` (or the
`RouterFence` a lease-fenced account gets instead). Each id lapses on its own release's
deadline and `ReleasedTwapRecord` is capped per account, per id length and per box, so
an account cycling Delegated/Cosigned cannot grow it. **The bar and this
record are memory-only and have gaps** (after one, a saved copy of a released TWAP
restores as running): a box restart, a user move to another box, the 48 h
lapse, and a Cosigned choice made while this box holds no DELEGATED resident for the
account all let a Delegated device that missed `mode_released` hand its key over again
(accepted by the lead as a limitation, 2026-11-28; `DELEGATED_RETENTION.md`). The caller contract is in
`docs/plans/callers/delegated-action-frames.md` -> "Mode release and claim".
**AGT-383 slice 1, in-place return:** an account built COSIGNED and later upgraded still
has its browser signer, so its release does not stop or rebuild it. `return_delegated`
runs instead, in one step under the `accounts`, holders and signer locks:
`AccountSigner::return_to_browser` (the reverse of `upgrade_proven`) reinstalls the
original remote provider, drops the alias map, revokes the resident key and returns the
link from server-owned to the joining socket (`SignerLink::return_to_browser`); the bar
is set as for a release; parked holders and every other socket's DELEGATED hold are
detached (told `mode_released`), since a DELEGATED device cannot sign; the joining
socket takes the hold. A DELEGATED hold is found by the mode it was admitted with
(`Holders::delegated_holds`), not only by its later confirmation: the session confirms
after `join().await`, and a hold still unconfirmed at the switch once survived it,
then confirmed, parked, resumed and took the link (Review B, #3906). Any DELEGATED hold
or confirmation after the switch (a probed DELEGATED join past its mode check,
`resume_delegated` past `release_parked_label`, a late `confirm_signing_mode`) rechecks
the account's mode under the holders lock and is refused with `mode_released`. The actor, its chases and TWAPs are never told anything; COSIGNED
tabs stay attached and hear `actualMode: cosigned`. A signature in flight (an algo mid-sign)
refuses the switch with transient `mode_transition_busy`: that work finishes under the
resident alone and the bar is not set. `park` and `resume` skip a holder the switch
detached (`Holders::detached_sockets`), so a DELEGATED device can never take signing on
the COSIGNED account; a detached socket that holds again (a COSIGNED rejoin with its own
proof) is an ordinary holder and parks normally, and its one close consumes the entry.
The joiner's own other DELEGATED labels are detached too, and a label detached from a
socket that keeps another alias loses `holds_label` (`Holders::detached_labels`). An
AGT-79 dispose decided before the switch rechecks the mode under the accounts lock
(`dispose_departed_delegated`): a returned account that is still held is kept. Holds
report the locked decision (`HoldOutcome`). Every path that drops a join releases its
hold too (`Session::drop_unconfirmed_join`, like a closed socket): a DELEGATED confirm that
did not commit (released, or its token expired during the join) and a refused or released
post-join hold (`commit_join_hold`). A last DELEGATED holder leaving then arms retention, or
evicts an already stopped account, instead of pinning the key past its bound. A resume never passes the bar, even with
`claimDelegated` (`delegated_bar_set`). From
then on the ordinary COSIGNED lifecycle applies (60 s resume window, 15 s signature
timeout). An account built DELEGATED (no link) is still released and rebuilt as above
until slice 2. A proved DELEGATED join upgrades
a supported COSIGNED resident without replacing its actor, orders or algo jobs.
Public-key handovers locally match the candidate to the original provider's
completed Ethereum/Stark binding or canonical Ed25519 public identity. Schnorr
pins its routed registered key before the original provider is published, then
rechecks registration against that immutable binding and the candidate on join.
Already-promoted actors compare their actual installed resident key. Unpinned
legacy actors refuse explicitly with `mode_transition_unavailable`; a new lookup
cannot invent their old key. Captured init/lease/expiry guards and exact actor
binding survive every lookup. Same settings never revive a retired proof.
All outstanding original sign futures/setup work must join before handover; busy
handovers refuse transiently without canceling or replaying them. Engine-owned
address seals, nonce ownership and original opaque refs survive unchanged;
only dispatch refs map by identity role to the protected resident refs.
Account-owned signer control retains the protected erasure authority; engine
dispatch handles never retain it. Reconfiguration shares that authority between
accounts, and the last account owner drop erases retained engine handles.
Confirmed joins and upgrades publish `account-signing-mode` to each confirmed
registration's label/instanceId. Refusals have attached=false and no actualMode.
An actualMode `delegated` confirmation also carries boolean `returnsInPlace`
(`Account.link.is_some()`): true means a Cosigned choice returns the account in place
with its algos running (AGT-383); false means it is released and rebuilt. Cosigned
confirmations omit it; clients treat absence (older boxes) as false.
Every confirmation carries `accountDigest`, `notify_scope().account_digest`: the
id realtime events and host notifications name the account by (the REALTIME_EVENTS_v1
Phase 0 account join). Its field is the events crate's `AccountJoinV1`, serialized
into the data, so clients read it through that generated type and `isAccountDigest`. Clients keep it with their account; absence means an older box.
A `releaseInPlaceOnly` init (the page promised the algos keep running) refuses a
resident with no link with transient `mode_transition_changed` and changes nothing.
Socket handover and possession verification precede any transition. A verified
resident public-key join uses the local key proof, not an unsigned startup read.
Coinbase COSIGNED proves its opaque CDP key through native JWT/private startup,
with server-owned claims and a signature-only reply. DELEGATED CDP handover
remains explicitly proof-unavailable; no fallback selects another signing mode.
Legacy and typed full-write method admission both use this shared eligibility.

DELEGATED uses `prepare_protected_local_signer_for`, including wallet key-only/agent
layouts. Guarded handover strings move into the zeroizing native options for
that setup; only its provider, identities and required public metadata remain.
Hyperliquid wallet addresses survive construction and resident reconfiguration.
Opaque `TrustedSignerState` carries non-JSON setup facts through native config,
including Paradex derived-key validation, for both the probe and resident actor.
It cannot be claimed by client JSON or applied to a different venue. The shared
admission/probe algorithm, lifetime checks and refusal classification are unchanged.

Key-only setup keeps its private scalar in the sealed credentials' `signingKey`,
never `InitPayload.key`. For that mapping the public init key equals `subkeyAddress`
and the sealed public key; it remains in the unchanged HPKE context. Other
mappings reject `signingKey` and empty signing secrets. The canonical registry
setup validates the material before the unchanged private-startup proof. There
is no fallback to the old scalar-in-init layout.

Bybit keeps its published identity digest and remote `keyId` in both modes.
Other hosted venues key private accounts by canonical public identity (see Hosted
private identity); identity does not gate DELEGATED or COSIGNED admission.

Private COSIGNED admissions require possession proof independently of
DELEGATED hosted eligibility. The COSIGNED proof-ready catalog does not restrict
DELEGATED's shared probe. Both modes share refusal classification, token/lease
checks and account attachment. A private account is never attached
as a fallback when its possession proof is unavailable. Exact Bybit base/inverse/demo/spot,
Binance base/PM/inverse/spot/options, OKX base/demo and EEA mainnet/demo, Bitget base/USDC,
Blofin, KuCoin Futures/Spot, Phemex, BingX, MEXC and Crypto.com names have native private-startup HMAC proof coverage.
Exact HyroTrader challenge accounts reuse native Bybit-shaped private-startup
HMAC reads on the server-owned canonical native origin. REST and derived public/
private WebSocket endpoints come from that origin only, never init URLs or a
Bybit fallback. Testnet has no native origin and remains refused before I/O.
The same positive, different-key, replay, foreign-socket, consumed-response and
resident-preservation controls cover this exact catalog name. Private socket
fixtures also check the real HMAC and correlated handshake before snapshot reads.
Bybit inverse retains its inverse-product and Brazil-site session controls. Phemex
uses its native USDT/USDC account reads and expiry-bound REST/private-socket
HMAC proof with wrong-key, replay and foreign-socket controls.
KuCoin Spot uses its own production origin and native account/active-order reads,
plus the signed private read-feed token request. Its proof fixtures verify request
and passphrase MACs; public discovery cannot substitute for private proof. Testnet
remains unavailable. Each new COSIGNED socket proves its own key before attachment.
Exact WOO additionally uses its native v1/v3 private account reads and private
socket HMAC authentication, with wrong-key, replay and foreign-socket controls.
Exact Bitunix uses its existing native private-startup venue round trip and
double-SHA256 secret-suffix signer, with independently checked synthetic private
reads and wrong-key, replay, foreign-socket and resident-preservation controls.
There is no server-local proof shortcut or trading write in that probe.
Crypto.com proves its signed native JSON positions, balance and regular/advanced
open-order reads, with wrong-key, replay, foreign-socket and login-switch controls.
Kraken Futures keeps nonce-free REST. Its temporary native probe also requires
a fresh venue-issued private challenge, matching primary-key subscriptions and
all three private-feed acknowledgments; REST loading alone cannot admit a join.
Connection replacement, close and captured-owner retirement revoke that evidence.
Variant tests pin product routes, origins and demo headers as well as the
wrong-key, replay, foreign-socket and resident-preservation controls. BingX perpetuals
prove signed private account reads independently of API-key-only listen-key acquisition;
Spot and testnet do not inherit that proof. MEXC mainnet uses native signed
position-mode and account reads, with private-stream HMAC and wrong-key/replay/socket
controls. Its missing sandbox remains refused; public discovery is not proof. Other
private COSIGNED joins return the typed `proof-unavailable` init refusal.
AsterDEX readiness is V1 HMAC only: both Session and Registry checks inspect
the init shape. Address-prefixed keys or nonempty main-wallet application IDs
retain `proof-unavailable` before signing or probe IO. The admitted V1 shape
carries explicit native `asterdex.apiVersion: "v1"` through setup and settings;
its signed native account reads and real device codec have wrong-key, replay,
foreign-socket and pending-isolation controls. Wallet V3 proof remains separate.
A pending COSIGNED signer belongs only to its joining connection; probe frames
are consumed internally. The shared local-proof strategy captures canonical
server-owned identity facts before entering the same proof queue and pacer.
It issues a closed admission challenge and verifies the raw reply against the
actual receiving socket, or verifies the temporary protected DELEGATED provider.
The permit records its socket only after verification; final attachment checks
that receipt, the original instance/token/lease and the local admission deadline.
Exact Hyperliquid and Hyperliquid Spot select this strategy from captured
`hyperliquidSignerAddress`, network and main/vault scope. Their device family
signs the closed admission statement with its existing opaque secp256k1 ref;
missing facts refuse without unsigned-read fallback.
Exact GRVT selects this strategy with the authenticated owner and the captured
`grvtTradingAccountId` and `grvtSignerAddress` used by engine construction.
Both fields are required before proof; API-key login cannot prove its separate
ECDSA scalar. Before holding an existing DELEGATED actor, local admission also
compares the captured public key with the actual installed resident key; stale
init metadata cannot substitute for that binding. Local secp256k1 recovery verifies
a fresh account/attempt-bound
admission statement, never a venue transaction. This proves possession, not venue
authorization: ordinary startup retains login and private-read validation.

Exact Lighter and Lighter Robinhood select it after a routed, bounded registration
read on the captured account/API-key slot. The projection includes the registered
Schnorr public key and exact network. A slot queue prevents label-based parallel
proofs. An existing actor's incarnation and immutable pin are captured before
lookup; retirement or replacement invalidates that attempt. Final attachment
compares the proved key with that pin or a fresh cold-construction registration
read in both modes. DELEGATED also matches the actual provider before publication;
rotation refuses without constructing an actor or changing a resident.
Exact Backpack selects this strategy using its captured canonical base64
Ed25519 API public key and authenticated owner; malformed keys refuse before
signing, without falling back to private-startup reads.
COSIGNED Paradex selects this strategy using the captured account address and
subkey public key, authenticated owner and network. `init.key` must be the account
address. Missing or invalid fields refuse as `signing-mode` and a mismatched `key`
as `unverified`, never `proof-unavailable` and never through private startup.
Hex spellings of one account share an identity and a fingerprint, so another
spelling attaches or resumes the same resident; attachment refuses a resident of
another account. DELEGATED Paradex joins are unchanged.
The prepared Paradex family links the device recipe; its real-WASM Session
controls use SAFE_CEX_PARADEX_JOIN_WASM and explicit --ignored selection, and CI
runs `harness/paradex-join-proof.integration.mjs` on the combined engine. This
WASM change does not remove either separate live Hosted test gate.
Other public-key venues remain unavailable unless a synthetic fixture supplies
a binding; their device integration and authoritative per-family facts must
precede activation. Matching COSIGNED repeats
require the same socket-admitted mode and identity/settings; refused proofs never
change that mode. Resumed COSIGNED
accounts retain that admission provenance. The exact wire names and
rollout boundary are in `docs/plans/callers/cosigned-join-proof.md`.

OKX EEA mainnet and demo prove signed config before keyed discovery and require full
private startup. One re-signed `50113` retry is allowed per bootstrap read; a
second consecutive refusal is permanent. Exact EEA demo additionally requires
one `x-simulated-trading: 1` header on every private startup read.
The captured admission budget and socket/init/token/lease fences are unchanged.

ApeX remote signing uses the existing device `apexomni-batch` codec for native
REST/login graphs and atomic contract dependencies. Only opaque OmniKey refs
are installed. Exact `apexomni` COSIGNED admission proves API credentials through
native account, account-balance and open-orders reads, with wrong-key, replay
and foreign-socket controls; this never proves OmniKey/L2-seed possession.
A refused proof read fails the join without a second signature: the venue crate
no longer sends ApeX's whole-second legacy read resend (AGT-75).

Exact `binanceoptions` mainnet proves possession through its existing signed
EAPI margin-account, position and open-order startup reads. Public exchange-info,
ticker and mark responses never establish possession. Tests cover wrong keys,
replay, replies from other sockets, consumed responses and retired connections
through the same native probe and Session fences; Options testnet stays refused.

COSIGNED catalog accounting runs in `sdk-rs/harness/cosigned-catalog.test.mjs`.
Each exact `remoteSigning.enabled` venue owns one JSON record under
`src/delegated/cosigned-proof-catalog/`: excluded records carry a nonempty reason;
ready records name their actual probe and Session test sources. The server build
validates all declarations and derives runtime readiness and shared fixture
cohorts. There is no shared list to edit when a venue proof lands. Follow
`src/delegated/cosigned-proof-catalog.md` for the record schema and migration.
The declared/helper/production census is 45 / 41 / 36; disabled metadata remains visible
in accounting. Cargo signing features are only a family cross-check. The catalog
changes no DELEGATED eligibility, client fallback or signing/origin policy.
Partially-ready `asterdex.json` requires the closed `excludedShapes: ["v3"]` field;
V1 readiness never accounts for its unimplemented wallet proof. The accounting
test rejects missing, duplicate, stale or unknown shape exclusions.

Shared admission serializes temporary proofs by verified user, credential and
venue/network/site scope. One proof runs with at most four waiting reservations;
overflow uses the existing transient refusal. Labels, settings, routing and
signing mode do not split the queue. Waiting uses the existing proof deadline
and rechecks captured token, init and lease authority before native work. The
active reservation remains on the engine thread through probe cleanup, including
cancellation. Reservation counts retire under the same map lock as admission,
so concurrent final cancellation removes idle entries even while destructor
fields still retain queue references. No successful proof is cached.

Admission refusal diagnostics use `hosted.admission_refused`, with a server-issued
attempt ID (or null before an offer), a catalog-validated venue, refusal kind,
stage, transient flag, classified error kind and integer venue code. The attempt
context follows its original pending verification. Never add credential identity,
account labels, tokens, signatures, handover bytes, raw venue messages or payloads
to these lines. Diagnostics do not change admission or retry classification.

The v1 `init_unverified` error metadata includes closed `reason_class`:
`key_rejected_ip_or_permissions`, `key_invalid`, `venue_unavailable` or `unknown`.
It derives only from the captured venue and typed private error kind/numeric code.
Permission failures and the Binance -2015/-2014, Bybit 10003/10010 and OKX
50110/50111 auth refusals use the broad key-rejection class; other invalid/expired
keys use `key_invalid`. Network, timeout, rate-limit and venue-unavailable errors
use `venue_unavailable`; missing/unrelated evidence stays `unknown`. Numeric
namespaces are scoped to exact venue families, not prefixes. HyroTrader's
ambiguous 10003, and any uncoded Hyro `authInvalid` (its private-auth denial has
no code), stay `unknown`: a disabled challenge can reject an unchanged
valid key, as its Bybit CLAUDE contract documents. This is coarse
recovery guidance alongside the fine-grained `error_kind`. Auth refusals may carry
a bounded, scrubbed `venue_message` from the private probe. The original error text
and registration binding remain compatible with older clients. After attach,
both modes use the native `auth.rejected` engine event with its kind, venue code
and scrubbed message. The private diagnostic excludes the venue message.

## TWAP restore binding

Native TWAP restore authority carries both the verified owner and generation.
Identity-keyed accounts seed that binding from the registry identity digest;
other native accounts retain their verified user binding. Label changes do not
change identity or generation. Native identity restoration can remap matching
persisted labels only after preserving both owner tags; missing/stale generations
never inherit the current generation. Algo inputs capture this binding alongside
any typed action receipt, and both guards survive deferred dispatch. Typed v1
TWAP-state rows carry optional safe-integer `ownerGeneration` through validation
and fingerprinting without backfill; the native restore gate remains mandatory.

Settings rebuilds share the protected resident owner with the published successor.
Retiring the replaced actor preserves that successor; explicit disposal or the last
account-owner drop still revokes the provider while engine handles remain.

Retention captures disconnected labels until its deadline, so identity-keyed
lookup, explicit disposal and public-fallback refusals survive resume-grace expiry.
An unjoined label matching multiple identities refuses instead of choosing one.

Stopped DELEGATED accounts keep live holders for final stop notices. A resumable
disconnect releases that stopped holder through the normal release path instead
of parking it or restarting retention; the final live holder leaving evicts the
stopped account. Owner and account-incarnation checks still isolate late cleanup.

## DELEGATED order frames

Sam's 2026-11-11 policy allows activation with place and reduce-only close before
amend, venue cancel, cancel-all or nuke. `delegatedActivationScopeV1` preserves
that activation minimum; its four later-action fields reflect runtime typed-write
availability for the selected hosted venue. This metadata grants no admission.
The existing compiled feature,
hosted venue support, runtime frame switch, router ledger and per-connection
ownership/registration checks remain required. `DELEGATED` is the host's
per-user feature flag, not a new box environment variable. SDK `activate` checks
it before using the advertised partial set. Hosts query `/account/capabilities`
with `?exchangeName=<joined venue>` (or `/capabilities` with the same query).
`delegatedVenueV1` must match the joined venue; the unscoped response advertises
no actions. Unjoined handover requests must include `data.exchangeName`;
a joined account may supply its stored venue. The init remains
`signingMode:"delegated"` plus `sealed`, with no venue-specific mode field. Unsupported legacy method aliases
also return `DelegatedActionUnavailable` before a native plan is produced. A
close remains a placement with `reduceOnly: true`, using the existing outbox and
venue enforcement. Queued-intent cancellation remains a separate router operation.
Raw exec and chaser/TWAP starts, resumes or running-state restoration return the
same named refusal. Paused TWAP restoration and existing stop/cleanup controls
remain available; this does not resume or replay an interrupted intent.

DELEGATED `order.submit` messages use the existing method translation,
native command completion and order audit. The request ID stays the intent UUIDv7;
Hyperliquid/Spot client order IDs are `0x` plus its 32 lowercase hex digits;
Bitget, OKX, BloFin and Binance PM use the bare 32 hex digits. Bybit and other
compatible text adapters retain the UUID. Lighter/Robinhood, Binance inverse,
AsterDEX, Kraken and MEXC receive no caller venue ID, per the spec's supported-ID
condition; receipts keep `clientOrderId: null`. WOO also receives none: until
2026-11-19 it got the UUID, which WOO refuses, so every plain market submit failed
before the venue. A numeric WOO ID needs NX router and SDK outbox outcome checks
to accept it before the box emits one. The router UUID/fingerprint ledger
remains primary dedupe in every case. Backpack and GRVT also omit the caller ID: their numeric fields cannot carry
the UUID losslessly. HyroTrader omits it because the native codec supports no
caller IDs. Bitrue omits it because its adapter caps caller IDs at 31 characters,
below both lossless forms. Those native validators are unchanged; explicit unsupported caller
IDs still refuse. Bybit protection also omits its unsupported caller ID and
reports null, as do orders whose adapter refuses a caller ID by shape
(`trigger_refuses_caller_id`: BloFin, Phemex, OKX, Bitget, KuCoin, Bitunix, ApeX Omni,
Crypto.com, Binance (USD-M/Spot/PM), BingX, Paradex, Coinbase/Coinbase Spot; AGT-46/#3758/AGT-110). Adding a newly hosted
venue means auditing its adapter's caller-ID guard first. A pre-dispatch refusal of
such a submit also reports null, since no ID was sent (`OrderReceipt::Placement`'s
`caller_id`). Other modes keep `callMethod` unchanged. Pending joins
and elapsed ages of ten seconds or more refuse without a write. New replies
use the existing instanceId registration helper. The NX router must durably
record submits before forwarding and expose acknowledgements only after commit;
the server supplies no dedupe ledger or queued-order storage. `order.cancelQueued`
is a router operation and never becomes a venue cancellation. The interception
contract is documented in `docs/plans/callers/delegated-order-frames.md`.

Placement completions (`settle_intent`) send `refused` with `error.outcome:
"rejected"` and the venue's message only when the engine marked the whole order
`rejected` and its detail carries no partial IDs/count, non-`notSent` element or
`protection`. Every other failure without `notSent` proof, including a partially
accepted split/multi-leg placement, is `unknown`/`unknown`. NX shows `rejected`
as the venue's refusal; the SDK still keeps the intent unknown and never resends.
A successful completion is `placed` only with one native ID, or (a single bracket on a
venue that places its legs after the entry: OKX limit/market, Binance limit/market and
stop-type, Kraken limit; `order_contract::bracket_protective_legs`) one entry ID followed by
exactly its separately placed legs, reported as the entry (AGT-111/AGT-112; live: OKX and
Kraken limit, Binance USD-M stop entry; the other Binance shapes rest on the adapter trace).
Where legs are expected, a lone ID is a missing leg and stays unknown. A `conditional`
entry (and an OKX stop-type one) with legs counts none: OKX, Binance USD-M/PM and Kraken
refuse it before any write (AGT-115; OKX and Binance used to drop the legs). Ten more
adapters refuse the entry kinds whose legs they would drop; `delegated-order-frames.md` lists them.

Whole-action guards before any native command return their real `notSent`
reason; guards after possible effects remain unknown. Typed completion audits add
only closed `result_shape`; initial refusals log `stage: preflight` and the real reason.
Expired-token submits/actions receive correlated `notSent` receipts during the
unchanged socket grace. Queue cancellations cannot prove an earlier intent was
unsent and keep their existing expiry handling.

Receipt sequencing belongs to each registration output and is shared by its
clones. Replacing or retiring that registration also retires its order receipts;
successful same-resident re-verification follows the same replacement lifecycle.
Existing method/signing envelopes retain their lifecycle. Sequence exhaustion
signals reconnect without wrapping the counter.

## DELEGATED action frames v1

The additive `order.action` family dispatches amend, venue cancel, cancel-all and
nuke on the admitted DELEGATED account, using its own venue. `delegatedOrderActionsV1` follows
the existing feature/hosted-venue gate and `TEALSTREET_DELEGATED_ORDER_FRAMES=1` startup
activation. Each session captures activation at creation; changes require the
existing box drain/restart and fresh admission. Hosts also require the router's separate
`delegatedOrderActionLedgerV1` and the two original frame/ledger flags. Requests
bind UUIDv7 identity, version, action kind and target IDs in a separate canonical
fingerprint domain. Dedicated action receipts use the full method translator
after that admission; legacy aliases keep the separate place/close restriction.
Placement's four frames and fingerprints are unchanged.

Amend/cancel/cancel-all use the existing method translator, native command
completion and audit. Internal action dispatch carries the original deadline
through cancel-all symbol reads and command translation. Each native command
rechecks both expiry bounds and its captured registration after any startup wait and
immediately before dispatch. Expiry stays unknown without a notSent proof.
Nuke uses the account's existing native algo-host nuke,
awaiting cancellation and closing legs; a partial/interrupted action stays
unknown. Actor-queued nuke work carries the original registration and rechecks
its liveness, account holder and IO authority after load waits and after the
actor's store read. A server-owned account-port adapter also rechecks that
registration and both captured expiry bounds before every native command,
including close legs after an awaited cancel. Nuke receipts carry the original
monotonic age deadline and UUID expiry through startup and actor store waits;
neither wait resets the budget. Expiry blocks every remaining native leg and
returns unknown with an expired message, without inventing a notSent proof.
Retirement fences new legs and drops stale outcomes; already handed-off work
remains uncertain. An aborted/abandoned nuke settles unknown on
its captured output, never another owner's registration.
One exception to that limit (TEAL-1034): cancels of the stopped algos' own orders that only
remove risk get 15 more seconds and at most three tries. Every new send in a nuke must use
`AccountPort::command`; never route one through `cancel_own_orders`. Contract: `DESIGN.md`
"Cleanup after a nuke's limit".

Pre-dispatch order refusals emit journal-only INFO `order.pre_dispatch_refused`.
Its closed reason class, catalog-validated venue (or null) and closed operation
never include IDs, labels, credentials, payloads or raw error text. Admission
reasons distinguish runtime, pending proof, mode, holder, registration and drain
without changing those predicates. Receipt-bearing actor Nuke/Algo work also
logs its owner, expiry, IO, admission and load refusals before its first dispatch.
Receipt completion and later native-leg failures never mint this whole-action
pre-dispatch event. Grouped Session command refusals use the separate bounded
INFO `order.leg_pre_dispatch_refused` with the same closed fields: no earlier-leg
handoff proof is inferred, and group uncertainty/settlement remain unchanged.
Normal amend targets remain id/symbol only;
reduce-only LIMIT price amendments use the ordinary native amend path.

Typed action outcomes are `applied`, `refused` with a proven `notSent`, or
`unknown`. Multi-leg failures and errors lacking no-dispatch proof are unknown.
An amend whose engine-store target is a stop/take-profit/trailing row, read
before dispatch, settles an authoritative ID-less completion as applied with
`protectionApplied` (Bybit Full stops edit via trading-stop; AGT-40 reported
9/9 such edits as unknown). Ordinary ID-less amends stay unknown.
Every raw typed-action payload checks recursive key uniqueness before `Value`
conversion: placement arrays, close orders, scheduling values and algo data.
Schema rejection follows binding/hash checks and precedes ACK or native work.
Typed TWAP starts validate the connection-local label before translating it to
the shared identity actor's original label. Restoration retains the persisted
identity owner tag and the native book's ownership checks.
Every cancel-all leg settles through its shared completion group, including
pre-dispatch lease, capacity and command-ID refusals. A locally unsent leg
cannot refuse the whole action after another leg may have crossed physical IO.
Receipt counters share the existing registration lifecycle and size bounds.
`order.actionCancelQueued` belongs to the router and never issues a venue cancel.
A matching live registration keeps its output and shared receipt sequence while
replacement verification is pending. This does not admit new writes; unmatched
or retired bindings retain their existing rejection and fallback routing.
Rejecting that frame uses the ordinary error envelope: it supplies no proof
about an earlier action and cannot fabricate an action refusal or negative ACK.
See `docs/plans/callers/delegated-action-frames.md` and the shared synthetic
`tests/data/delegated-actions-v1.json` contract.

## Automation dispatch (TEAL-656)

`/proof/automation/dispatch` (`src/automation.rs`) runs a router-signed trigger action on an
existing DELEGATED resident, found by owner and account digest; it never builds or revives one.
Access is not enough: verify the Ed25519 envelope first. The envelope and the action fingerprint
carry `venue`; an account on another exchange is `accountNotFound` before anything runs. Markets
come from `named_account_market` with the store's instrument labels (they tell a stock from the coin with
its ticker), which refuses a tie, another contract multiple or a near miss with the `choices` it names; never `resolve_account_market`, which picks one by volume. Market,
allowlist, size, cap, then the enforced-risk interim, in that order. Only what the venue holds to reducing, a close
from a current position list and a spot sell of held coins may exceed the cap (`Sizing::capped`, `check_close`);
never let a plain opposite order, a stale list or a stale coin balance through. A spot venue calls
`Store::currency_balances_read` where a whole REST balance lands, never where it revalues old rows, or its
account stays `balancesStale` after a gap. Every exemption is in the audit (`capExempt`, `capped`). Placements use the socket's translator and its receipt
builder (`intent_receipt`). Contract: `docs/plans/callers/teal-656-automation-dispatch.md`.
One dispatch runs at a time per account, in arrival order (`src/automation_lanes.rs`). Keep the
`Turn` with the work in `automation::Run`, not only with the route: the work outlives the route.
Match repeats before checking expiry, by intent and never by `triggerId`: "expired" is proof of
not sent to the router. No other order path may take a turn.
Check and hand off each leg under one `User::admit`, which a drain waits for. `OrderSent` counts a sent leg, and every hand-placed
write on a server-run account, as pending until it is answered. A leg holds the resident key
(`AccountSigner::hold_resident`) from its hand-off until its answer.
The route skips the shared `/proof/*` limiter: each signed owner has its own rate there, and a refusal
is a remembered `busy` receipt, never a 429. `Action` and its nested types are closed; write a kind
without fields as `{}`, since serde lets a unit variant carry unknown fields.
A governed order opening reads the farthest-bracket record, folding in the farthest stop it carries,
under every label the box knows for the account (`Account::known_labels`) through the web app's
box route, forwarding the router's envelope unchanged. It is refused `bracketUnacknowledged`
unless every label answered (both sides), or `expired` when the envelope or intent is already dead;
a governed chase start is refused; expiry, intent age, drain, mode and fence are checked again after the round trip
(`src/farthest_brackets.rs`, TEAL-837). The interim refuses governed openings first, so this runs
once TEAL-835 sizes them instead. Contract:
`docs/plans/callers/teal-837-farthest-bracket-fold.md`.

## Grids

`src/algo_grids.rs` hosts `safe-cex-algo-grid` (contract: `STRATEGY_BOTS_PHASE0_CONTRACT_v1.md`
in tealstreet-next, sections 8 to 10). What is easy to break:

- **A grid never ends by itself, so nothing may wait for one.** A drain pauses every grid within
  `RECOUNT_EVERY`, and a paused one with no order out is not a running job. Only the user resumes.
- **Grids run only while the server signs.** An account can go back to its browser's signature in
  place, so `Running::server_signs` is asked each time and `page_signs` is not enough.
- **The store's leverage is a guess until the venue is asked**: Hyperliquid seeds one. `grid:plan`
  reads it first, and a start without that read is refused. A restored grid's market
  is read as soon as it is taken up (`Grids::check_restored`), because it is then held to the account
  as it is now, and a resume waits for that. What fails is tried again each minute.
- **A fence sends nothing**, not even cancels: the next owner may be trading already. Every other
  stop cancels the levels in the same 8 s window as the chases and TWAPs.
- **Clients restore from the last `activeGrids` frame**, so it is flushed before the engine ends.
  `Grids::publish` also runs on the recount, since a grid can pause with no feed change.
- **Each pause has its own notification key.** A grid can pause many times under one id.
- **Only the typed v1 actions reach a grid** (`full_writes/grid.rs`, advertised as
  `delegatedGridV1`). In a plain `msg` frame every `grid:*` op but `grid:stop` is refused as it
  arrives (`untyped_grid_refusal`), not when it is handled, as the account can go from COSIGNED to
  DELEGATED while it waits. `TEALSTREET_GRID_STARTS` is the operator's switch for starts,
  resumes and restores. It does not change the flag. It is off unless it is `1`, until traders
  can start grids; then the default goes back to on. Tests set `Running::grid_starts` instead. Off, a grid that ran before a restart can't come back to put
  a stop on its part fills, so do not turn it off while traders have grids.
- **An op that waited through a change of signer is refused** and the trader is asked to send it
  again (`Running::outlived`, by `Account::signing_generation`).

Not modelled: Hyperliquid's margin tiers for very large positions. Maintenance is taken as half the
initial margin at the market's highest leverage.

## Algo outcome notices

`warning`, `chaser:complete`, `twap:complete` and `grid:complete` reach every live tab/device
holding the account, as algo errors do, not only the signing socket: a
non-signing tab that missed an algo's end reported it as lost. Both ends are
kept as unheard, replayed with `replayed: true`, and survive a dispose like
chase ends. Correlated `callMethod:done` replies stay on the signing socket.

Unheard outcomes last 30 minutes from when they happened (`UNHEARD_TTL`; a replay
never extends it): iOS suspends the mobile app for minutes, and a woken app that
misses its chase's end reads it as lost. Each account keeps at most 32, oldest
dropped; at 4096 across the box an account replaces its own oldest instead of
growing (at most one over per account), and any insert first gives back the places
of expired outcomes on the box. Delivery is per device: the init `instanceId`
across its sockets, else the bare socket. An outcome stays owed to every device it
was sent to, plus each registration that held the account within the TTL (one
record per device, marked held every 60 s while it holds), until that device
proves it; one device's proof never cancels another's. Only a Pong echoing a
keepalive Ping written after the frame proves it (`out::Delivery`); no other
inbound frame does. `Joined` carries the joining socket's own outbox and queue, so
a replay reaches the joiner, not whoever signs. A same-socket re-init under
another `instanceId` (each NX reload, or a bare COSIGNED resume named by its init)
sends `Joined` with `replaces`, moving the socket out of only that record: another
label joining the same socket moves nothing. A record left with no socket was
replaced, not gone, so it is dropped with no bare departure or cap overflow, and
later ends are not owed to it. Its debts and earlier sends, proved through the
socket's own `Delivery`, are unchanged (#3864). Debts not held by a named device are
kept apart (the invariant is spelled out at `algos::Unheard`). Nobody holding the
account, with no bare client gone recently, leaves one any joiner may take and
then settle by its own proof. Bare clients (no `instanceId`) cannot be told apart,
so a bare debt (one told and gone, or one that left within the 30 min before the
end) is settled by no one and holds the entry to its expiry: bare clients may
receive an end more than once within 30 min, never zero times. An outcome names at
most 256 owed devices (`OWED_DEVICES`); past that the oldest device already sent it
is evicted, and the eviction holds the entry to its expiry too, as does any
`Devices` cap dropping a record or a bare departure within the TTL, or within the
TTL after a socket whose record a cap dropped was last seen holding. The departure
record costs about 1 KB per account (64 instants), bounded by the TTL. Entries are freed with the algo host; a
dispose or router fence moves the still-owed ones into the next init's notice.
Replay is in memory: a box restart or drain loses it, as does a lease that moves the
account to another box. NX never re-places orders on a repeated end (attached TP/SL
is keyed by the chase's `clientId`), but a repeat can repeat a toast. NX mints
a new `instanceId` per worker, so a reloaded tab is a new device and is replayed
an end it already proved while another device still owes it; the safe-cex
`AlgoControlWatch` remembers each chase end a tab heard in its sessionStorage,
keyed by venue and account (`tabSeenEnds`; chase ids repeat across accounts), and
never re-toasts it. An account remembers at most 64 devices (`KNOWN_DEVICES`): a
bare socket only while it holds the account, a registration 30 min past when it
last held it; bare sockets are evicted before any registration, then the
oldest-held. Each outcome remembers up to 256 devices that proved it
(`HEARD_DEVICES`); past that the oldest proof is dropped and that device can be
told again, a duplicate, never a loss. A device's debt outlives its record,
so 64 reloads while a phone sleeps evict the phone's record but the reloads that
never proved an end keep it owed; an end after that eviction is not owed to the
phone. Expected duplicate: while an end is still owed to anyone, every device that
has not proved it is replayed it on joining, so a fresh tab or browser within the
30 min shows "while you were away" for an end the user already saw elsewhere.

`twap:complete` (`{id, end: "completed" | "stopped", ordersExecuted,
ordersCount}`) is `TwapEffect::Ended`: every slice handed off, or the user's
`twap:stop`. No completed TWAP is ever listed in `activeTWAPs`, so without it a
page reads a normal finish as a lost TWAP (AGT-58). A halt on an unknown outcome
(`twap:outcome` tells it) and an account disposal (`terminate_all`) send none:
a disposal must never read as a normal end.
With "Limit orders" slices, `completed` arrives one slice interval after the
last slice's placement settles, once cancels for its unfilled slices have been
requested. The stated duration is the target: a late placement answer delays
completion by the same amount, and if every slice fills first it completes then. It does not prove none still rests: those cancels settle
afterwards, and a failed one is reported on its own (`algos/twap/README.md` →
"Limit slices end with their TWAP").

## Classified admission refusals

`init_unverified` carries optional typed `error_kind`, JS-safe integer
`venue_code`, and a closed host-owned `stage` from the actual ProbeRefusal.
Probe/session completion and early handover refusal paths preserve those fields
through the initiating account and registration output. Unknown classification
and absent venue codes stay absent; no raw venue text enters the new fields.

## ApeX encrypted seed

ApeX handover accepts optional `omniKeySeed` exclusively inside the sealed
credential schema. The in-place parser erases input and owns the field in a
zeroizing string. Admission copies and construction transfer it to canonical
ApeX protected setup, which installs `primary.extra.zklinkSeed` with hex encoding.
The field is never public init/engine JSON, a fingerprint or wallet signingKey.
Other venues, mixed wallet layouts and non-65-byte hex seeds refuse. Monitoring
without a seed remains unchanged and supplies no placement-signing capability.

Retained DELEGATED accounts share the canonical protected owner through the sole
`AccountSigner`; escaped engine handles have no independent erasure authority.
The 48-hour clock starts only after the last admitted holder disconnects and is
cancelled only by admitted reconnect. Removal/off/key removal erase immediately
once the last live holder disposes; see DELEGATED holder-refcounted dispose.
For a selected proxy transport, token expiry is a terminal stop/erase with
recorded reason `proxy-token-expired`; there is no issuer renewal, direct
fallback or authority extension (Sam, 2026-11-20, AGT-37: permanent contract).
See `DELEGATED_RETENTION.md` for the retention and restart contracts.

## DELEGATED holder-refcounted dispose

AGT-79 (Sam, 2026-11-20): a page `dispose` or ping orphan on a DELEGATED account
detaches only that holder in `Registry::release_with_labels`. The shared actor and
resident signer keep running only while a LIVE holder of ANOTHER client
registration (init `instanceId`, kept in `Holders::confirmed`) confirmed a
DELEGATED request; otherwise `dispose_for` stops and erases as before. Before this,
one device switching that account to LOCAL/COSIGNED (which disposes first) stopped
it for every device. What never keeps the key: a COSIGNED tab attached to the
resident, a parked holder, and the leaving registration's own half-open socket
(detached with it, so its idle-out cannot start 48 h retention). Dispose requires
this socket's admitted label; unjoined disposal cancels only local pending work
and receives a typed refusal. Retained residents must first rejoin through the
normal proof or resume path.
Detachment and the keep decision run on EVERY disposed alias, including when the
socket keeps another alias. A detached label loses command authority through
`Registry::holds_label`, which session cleanup, order admission and the deferred
action guard check instead of the socket-wide `holds`.
Hard stops (`Registry::dispose`, signer failure, fence, expiry, drain, settings
rebuild) are unchanged, and COSIGNED disposal was already holder-counted.

**A COSIGNED page that removes an account can sign the stop's cancels (TEAL-1102).**
`dispose` with `signStop` hands `release_page` a `LeavingPage`; only the last holder's
release stops the algos, and it answers once with `account:stopped`. Until the algos
have stopped, at most 10 s, the link signs only commands `OwnOrdersPort` marked
`StopCancel`: cancels by id from a chase or TWAP, which cancel only orders they placed.
Never give EXEC that port, nor widen `cancels_by_id` to an account- or symbol-wide
cancel: both reach orders the user placed. `algo_stop.rs` reports every such order
without an accepted cancel, also on venues that do not fence command writes, which get
no signatures, and a placement whose answer was lost until the account's orders answer it: time alone never does. Contract: DESIGN.md.

## Host notifications (AGT-37)

DELEGATED notifications are REALTIME_EVENTS_v1 transitions on the event link
only (TEAL-655); the v0 HTTP lane is unused. `src/host_notify.rs` builds them
(`Draft` holds a typed v1 body) and `event_link::Outbox` queues them while the
link is on (`TEALSTREET_HOST_NOTIFY_URL` set, link not `off`); otherwise off,
including the warning timer. Retention arms `delegated.shutdownWarning` in its own task and emits
`delegated.shutdown` on expiry and drain. The algo host's `algo_notify::Tap`
emits `fill` (every fill, with a venue-account-scoped, user-independent `fillKey` and `placedHere`
from the native host's `own_placements` ledger, so the gateway can withhold a
fill another user's resident placed on a shared venue account; the box never
withholds, AGT-196, and `fillTokens`, hashes of the user, the init's exchange and account names and each framed fill the
push covers, so the phone can pair it with its own fill toast, TEAL-160), `order.rejected` (chase/TWAP placements only, through
`RejectTap`) and `algo.stopped`; it holds the signer weakly, so it never extends
the key owner's life. The gateway only logs the drain's `serverRestart`
shutdown, so a box stop (drain, SIGTERM, forced user drain) marks its
`AlgoInput::Dispose` with `server_stopped`, and the host sends one
`algo.stopped`/`serverRestart` per chase and TWAP it cuts short (AGT-119); the
drain waits for those before its bounded flush. Never re-promote the
resident-level shutdown to cover them. Build transitions only through
`host_notify::Draft` and the events crate's typed sections: never add a free-text
field, and never log the token. Contract, env vars and delivery semantics:
`DELEGATED_RETENTION.md` "Host notification lane".

## Reconnect resume needs the in-band proof

TEAL-376: the resume id is not a secret, so `resume=<id>` alone never resumes
or takes over a session, COSIGNED included. A socket that presents it
sends `resume {resumeProof}` as its first frame; `open()` registers the socket's
own proof and defers the session frame until then, and `finish_resume` checks
`Registry::resume_proven` (the open session's proof while it is still open,
else the parked entry's bound proof), the router fence and a user drain before
`resume` or `take_over`, and again after a takeover's wait; `take_over` also
checks the proof itself. A `dispose` for what that session still holds
(`release_unresumed_label`) needs the same proof. Any other first frame gets
`session {resumed:false}` and is then handled normally. `Parked::expires_at`
makes the 60-second grace a deadline at every claim, independent of its timer.

## Realtime events link (TEAL-653)

`src/event_link.rs` is the box's end of REALTIME_EVENTS_v1 §7/§8: one WebSocket to
the hub at the host-notify host's `/internal/events`, with the host-notify bearer and
`X-Tealstreet-Box`. `TEALSTREET_EVENT_LINK_URL` may override the path or scheme but
must name the host-notify host, since the bearer belongs to it; `off` turns the link
off, and no host notify means no link.

- The session task alone owns the socket and reads and writes it from one poll loop
  (`Session::wait`): a hub frame is applied as soon as it is read (at most
  `MAX_READS_PER_POLL` per poll, so pings and writes are never starved), and a frame
  is decided synchronously right before `start_send`, after the socket has flushed
  and is ready. Never split the socket or queue hub frames: that reopens the window
  in which a frame is decided under terms a later withdrawal, T1 downgrade or `slow`
  changed.
- Interest leases (§8) outlive a reconnect and lapse 2 minutes after their last
  renewal; renewing a lapsed key is a new watch. Send history is kept per account's
  watch (`Leases::watch`) and keeps pacing while that watch only shrinks (`paces`), at
  record and at every due check; a new lease generation (an added key, or one renewed
  after it lapsed) gets its first frame at once. A new
  watch reads stores at once; it and a changed `slow` re-arm the idle wake; a renewal
  does neither, so continuous renewals never hold back pings or polls.
- It publishes only DELEGATED residents still running (§22) whose own router grant is
  the owner's current one, enforced or shadowed (`Running::lease_current`,
  `Permit::current`); frames carry that grant's `ownerEpoch`, and custody, signing
  generation and epoch are checked again at the write; the last check runs under the
  resident's router-grant lock in the same step as `start_send`
  (`Observation::commit`, `Permit::while_current`). A frame is prepared, then
  rechecked (leases, silence, deadline; a state frame with no known lease coverage is
  refused at the hand-over), then committed. The socket is never polled at or past
  silence or a write's deadline. A frame is decided only once all
  readable hub input is applied (up to `CATCH_UP_LIMIT`, then that frame is skipped;
  pings, gaps and store polls never wait for input). A store read answered past
  `READ_TIMEOUT` is dropped. Once input is busy, the rest of that poll's state frames
  are skipped without waiting again. Accepted limitation (lead, 2026-12-18): a signer
  return, native disposal or registry release/removal/replacement racing the
  hand-over can let one more read-only frame out under the ending epoch; the hub's
  custody admission and Phase 3 epoch frames are authoritative. Rationale at `observe`'s `commit` in `event_link.rs`.
- `positions` goes at the lease's cadence (never under `slow`) and at once on a change
  of side, size or `loaded`, a new epoch or T1 turning on; T1 only under a lease with
  `t1`. `observedAt` is stamped in the engine turn that reads the rows. `loaded` is
  `positions_complete()`, false while any leg's size is unreadable (such a leg is a row
  with an unknown size). Epochs are `box:boot:n`, `n` raised per account object and
  signing generation (`resident_epoch`, kept by the outbox).
- Silence is inclusive at 45 s after the last hub frame was read; pings go every 15 s,
  also during store reads and between writes; every write has `SEND_TIMEOUT`.
- Gaps are validated before the ledger keeps them, kept one per epoch with ledger-wide
  revisions, and resent each link until acked. Frames are only the events crate's types.
- **Transitions and epochs (TEAL-655, §7).** `event_link::Outbox` is the one queue:
  transitions take their epoch's `ownerEpoch` and gapless `seq` when queued, T1 only
  under a live `kinds` lease asking for that kind (else absent; asked for but not
  captured reads null), and go at once (the outbox wakes the link) in queue order,
  resent each link until the hub acks or refuses the id. It keeps the old caps (1000,
  200 per user) with live-only kinds evicted first; each loss is named in a `gap`.
  `epoch` frames sit outside the caps: the start (minted by `resident_epoch` from the
  account object and signing generation, so an upgrade or re-claim starts a new one
  listing the jobs it adopts), the newest running list (the algo host's recount, on
  change only, TWAPs once and never their slices), and one end. Only the algo host
  sends a list, and none once its Tap ended. Ends: the algo host after its final flush
  (`Fence` from the `RouterFence` handler with the list read before it pauses
  anything; `SignerFailure` from a `Dispose` marked `signer_failed`, listing what was
  running where the host took the stop; `ServerStop`/`Stop` otherwise); a stop site
  whose algo host is gone sends an empty end itself; `return_delegated` sends its own
  `Returned`, empty. A failed algo feed sends `algo.stopped {error}` per listed job
  (`Tap::feed_failed`) and then the emptied list; the epoch runs on.
- **Fill replay (§10.4).** The hub's `replay {owner, account, fromMs, toMs}` is queued
  on the outbox (`replay::Requests`, deduped, at most 256) and routed to the algo host of
  the DELEGATED resident it names under the owner's current lease (`AlgoInput::ReplayFills`),
  else dropped. The host reads the window once through the typed fills read
  `fetchHistoricalFills` uses (`Query::Fills`, no symbol, ms bounds, the account's venue
  budget), only on `replay::REPLAY_VENUES`, whose no-symbol read covers the whole account.
  The Tap sends each execution as a `fill` with `replayed: true`, no `clientPresent` and
  no push section, `occurredAt` the venue time, keyed `replayed_fill_key` (order and
  execution), with the live fill's AGT-196 `fillKey` and `placedHere`; `partiallyFilled`,
  since one execution never proves the order done. A window sends at most 100 fills, the
  oldest of each read. A read that covers only part of the window (`history.incomplete`,
  which `Port::settle` keeps for the replay's own command) sends what it read and warns with
  the reason and row count; a failed page or a budget refusal is read once more after 60 s,
  sending only the fills still missing.

## DELEGATED reconnect resume

AGT-54: a reconnect inside the 60-second resume grace re-attaches a parked
DELEGATED label without a key offer, handover or venue probe. `open()` advertises
claimable labels as `session.delegatedResume`; the client then sends
`init {signingMode:"delegated", resume:true, resumeProof}` without `sealed`.
`resumeProof` is the parking socket's in-band session-frame value: the resume id
rides the URL (with the proxy token), so it alone must never authorize a signer.
Only the socket whose resume consumed the id may claim, one label at a time, and
owner, label, venue, identity digest and `same_handover_settings` must match.
The claim cancels retention like any admitted hold and never revives a disposed,
replaced or retention-expired account. Every refusal is the transient
`resume_unavailable` init error, and the client falls back to the ordinary handover,
except on an account a Cosigned choice barred (a release or an AGT-383 in-place
return): that refusal is the permanent `mode_released`.
Clients send `resume` only for advertised labels, so an older box never sees it.

## DELEGATED intent clock skew

UUIDv7 intent time permits at most 5 seconds ahead of the box clock. Past age
still refuses at 10 seconds. Accepted positive skew emits journal-only INFO
`order.intent_clock_skew` with only closed `skew_bucket`: `le_1s`,
`gt_1s_le_3s` or `gt_3s_le_5s`; never add identifiers or raw clock values.
Action deadlines use the same bounded age, clamp future-key wall expiry to
arrival-time plus 10 seconds and retain the client-age monotonic bound. Deferred
work cannot renew that budget. The paired router policy must preserve its
coverage-quarantine and cross-clock safety bounds when adopting this tolerance.

## User-facing notices

Order/action receipt messages and algo interruption notices use plain wording
and at most one action; typed outcomes and receipt fields remain unchanged.
Proof-check details stay in `partial.proof_failed` diagnostics rather than the
Bybit action message. Cancel-warning cleanup still recognizes retained old text.

## Venue rejections in typed action outcomes

`order_actions::settle` treats an engine `rejected` error with no partial
evidence (IDs, counts, `partial`, `protection`, or a non-`notSent` element) as
`refused`/`notSent`, matching `order_frames::settle_intent`. Before AGT-68 a
definitive refusal such as OKX 51088 settled `unknown` and left mobile's sticky
"still unconfirmed" toast. Partial or uncertain failures stay `unknown`.

## Running algo amendments (AGT-97)

Typed v1 `kind:algo` carries `chaser:amend` and `twap:amend` to the same shared
Rust factories as LOCAL. Chaser accepts only limitPrice/offset/maxAttempts;
TWAP only intervalMs/remainingSlices. Identity and quantity remain immutable.
Finished/stopping/unknown jobs refuse; no stop-and-replace or in-flight order
edit. Future TWAP repartition retains every issued child and journal result.
The original registration/owner/deadline/IO fences remain; amendments also use
the start admission fence while draining. Synchronous amendment refusals and
drain refusals settle notSent (a drained start still keeps its pre-existing
interrupted receipt); accepted edits keep the existing unknown algo receipt and
reconcile through account events/state. Exact units/limits and mobile event
names live in docs/plans/callers/delegated-action-frames.md.

A `chaser:start` or `twap:start` refused for its option symbol (TEAL-426) also
settles notSent: nothing started. `is_option_start_refusal` requires the error
to equal `safe_cex_algos::option_refusal` for that op's requested symbol, so a
substring echoed through a symbol or venue message cannot settle a receipt.
Every other op and start refusal keeps the existing unknown receipt. The
server enables the algo crates' `options` feature.

## Hosted private identity

Private hosted registry keys use the verified user and canonical public credential
within its venue/network/site namespace and native product; account names remain
per-connection labels. Sibling products share credential scope, but have separate
actors and TWAP owners. GRVT login-key and provider-captured API passphrase changes
use explicit settings replacement, compared through process-salted digests.
Wallet public fields bind that credential; Lighter keeps its label identity because
its registered-key admission owns that read. Paradex keys on `subkeyAddress`.
DELEGATED construction derives the signer or Stark key from the sealed secret and
refuses a differing claim (`identity::check_sealed_signer`). This does not enable a venue or replace its
possession proof. See `docs/plans/callers/hosted-account-identity.md` for the host
fields and NEEDS-NX requirements. Existing public-only identities remain unchanged.
The non-Bybit TWAP owner moved from uid to actor digest; roll that release only
through the pre-roll check in `DESIGN.md` under "Drain and roll".

## Per-user admission and resident limits

`DESIGN.md` documents per-user proof/construction concurrency and pacing, the
DELEGATED live-plus-retained quota and explicit retained replacement, expired
idle lease reclamation, and sticky memory-lock health detail. Keep final quota
checks atomic with publication and mode upgrade; never select a live account
for capacity replacement. Socket-local topic/registration bounds remain separate.

## Per-user venue budgets and notification fairness

`venue_budget` owns host-only request allowances, separately from admission
concurrency/pacing and global venue limiters. See DESIGN.md for bounds and sizing.
Every new private transport must capture the registry's same user/family budget;
probes force startup, and write-owned read prerequisites use the write reserve.
Preserve typed rateLimited/notSent refusals before handoff and existing partial
outcome rules. Fill eviction and retry trimming stay within their owner;
lifecycle notices retain priority over fills at total capacity within the user cap.

## Box lease (shadow)

`src/box_lease.rs` records what one lease for the whole box would have done; per-user
leases decide. Never read its state from admission, sending, signing, events or the
per-user lease: that would give a shadow authority. Count a lapse's effect outside its
lock, since that takes the account locks. Contract: `DESIGN.md` "Box lease (shadow)".

`return-home` asks have their own request budget; keep every proof a connect waits for off it.
Set the released-idle mark only inside `idle_release_guarded`'s latch section, never after it.

## Resident movement guards (TEAL-659 prerequisite)

`purpose:"return-home"` idle-release requests and `protectResidents:true`
operator-drain starts refuse `delegated-resident` while an unexpired retained
DELEGATED provider exists. The retained-account check runs under `User::state`,
then `accounts` and holders, before installing or converting a latch. Refusal
leaves the signer, jobs and existing latch intact. Missing purpose, explicit
`recovery` and unprotected operator starts retain their existing behavior.
These guards do not export or migrate keys and do not advertise
`residentTransferV1`; the planned-roll transfer protocol is still pending.

Rebalance starts carrying `rebalanceAttempt` are create-only (TEAL-818): the
inventory's `rebalanceStartToken` is consumed under the same lock, every other
latch creation clears it, and replays must match boot, attempt, cap and mode.
Contract: `DESIGN.md` "Create-only rebalance starts".

## Resident Auto SL (TEAL-835)

`src/resident_auto_stop.rs` runs the enforced-risk crate's Auto SL maintainer natively for a
DELEGATED account, behind `TEALSTREET_RESIDENT_AUTO_STOP` (on by default since Sam's 2026-12-18
ship decision; `0` off), a delivered policy and no live holder. Contract and what is still missing:
`DESIGN.md` "Resident Auto SL". Held placements outlive a box restart or move only through the
ownership record's `holds` map, which clients are to save from `auto-stop-owned` (TEAL-875; TEAL-918).
That frame's `ids` name the resident's live stops (TEAL-656), so call `keep_confirmed` before publishing.
A failed stop placement sends `risk.autoStop.failed` once per side through the event link's
outbox (TEAL-984; DESIGN "Resident Auto SL" -> Risk events); build risk events only
through `host_notify::risk_event`, never a second envelope.
A first stop waits about 3 s for a causal orders read that shows the side empty, then goes without
one (a break in the watch stretches that, never for good; TEAL-1002, TEAL-1006): never make that wait unbounded, a position must not sit with no stop.
Its decisions are the crate's; change policy in the crate (TS
parity), never here. A client starts it by reporting its whole risk policy (`risk.policy`, DESIGN
"Hosted risk policy delivery"): a report without the exclusion, ownership, frozen and planned
records never does. The settings route raises no revision for those records, so never drop an equal one.

## Prices without a page (TEAL-1575)

Two minutes after the last page left, an account streams only the prices it needs: the markets of its
positions, orders, books and candles (the venue keeps those itself), and of its listed chases, TWAPs
and grids (`Inputs::algo_symbols`). `Account::follow_listeners` in the native host decides it, and a
page that joins widens it before its snapshot. Bybit and Bitget follow it (`Venue::on_ticker_interest`);
elsewhere all prices still stream. The other rows are read every 30 s and only to show: they have no
current price, so nothing opens on one. A chase or TWAP is listed as it starts and waits for its
stream; a trigger's opening reads the price first (`automation::price_read`, at most 2 s) and is refused
`sizeUnavailable` without one. Anything new that opens an order without a page must do one of the two.

## Old prices (TEAL-1577, TEAL-1578)

A price connection can drop while the account's own updates stay current, and nothing in the store
changes when it does. `AlgoStore::price_is_old(symbol)` tells; `safe_cex_engine::price_state` alone
decides. A symbol has no current price when:

- it never had one;
- **the connection that brought it ended.** The store remembers which connection brought each price
  (`Store::quotes_ended`). Only the exchange reporting that coin again makes it current, never time and
  never another message of the new connection. A coin that another connection brought stays current. A
  price that only a read brought ends with any price connection, as which one carries the coin is not
  known;
- that connection is silent for 45 s (`hosts/native/src/price_sockets.rs`). It ends the prices of its own
  coins only, just as a closed one does, so a silent connection never pauses a coin of another;
- no connection has brought anything yet and the price is over 5 s old.

A price of zero is none, and a frame of a connection that our side has closed makes nothing current.

Never judge by age alone: on a connection that stays up, a quiet coin does not have an old price, and a
heartbeat is enough to show that it is up. What each exchange sends when nothing trades, at most every:

| Exchange                                                                              | Heartbeat                                                                                                                                  |
| ------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| AsterDEX, Backpack, Binance (where it is probed), BingX, Bitget, BloFin, GRVT, Phemex | 5 s                                                                                                                                        |
| WOO                                                                                   | 6 s                                                                                                                                        |
| MEXC                                                                                  | 8 s                                                                                                                                        |
| ApeX, Bybit, Lighter, OKX                                                             | 10 s                                                                                                                                       |
| Bitunix, Hyperliquid, Kraken Spot                                                     | 15 s                                                                                                                                       |
| KuCoin                                                                                | 18 s                                                                                                                                       |
| Coinbase, Kraken futures (a heartbeat channel)                                        | 1 s                                                                                                                                        |
| Derive, Crypto.com                                                                    | 30 s                                                                                                                                       |
| Bitrue, Paradex, Binance's unprobed sockets                                           | interval not verified; one socket carries many coins, and no recording pauses over 1 s. Bitrue and Binance end one that is silent for 20 s |

An exchange slower than 45 s would pause its quiet coins: raise `SILENT_MS` with it. An adapter with a
shorter silence limit ends the connection itself, and the rule above applies.

Date a price by the engine's receipt, never by when a host read or copied it. After a connection ended, a
price the new one repeats unchanged counts as heard: `Store::update_ticker` finds out itself which
prices a message wrote, by a second pass on a scratch row, without telling the page (TEAL-1578). That
pass runs only until the coin is heard, so never while no connection has ended: `quoted_at` is not the
age of an unchanged price. An adapter writes only what the message brought, never skips a row because
nothing changed while `Store::awaits_quote` holds, and uses `Store::carry_ticker` for a row that may hold
earlier values. `hosts/native/tests/repeated_prices.rs` proves it on every exchange's recorded session;
add a new exchange there. A page is told nothing of this, so the actor sends the algo host an empty frame
(`Store::quote_news`).

An opening chase, and a TWAP whose parts are priced from the quote (limit or chaser parts), wait and
go on by themselves; the trader is told after 30 s. A closing one goes on. Auto SL moves a resting stop
only on a current price, by whatever write the venue moves one: the planner holds it
(`StoreView::price_is_old`), the trader is told after 30 s, and a position that grew is still covered at
once by the stop where it rests. A side without a stop asks the exchange for the price once, for at most
2 s, and then gets its stop on the best price there is; only Bybit and Bitget have that read, elsewhere it
goes at once. The browser's `ticker-interest` staleness is another thing (a symbol nobody subscribed to):
never turn it on here.

## Sizes on the phone's Lock Screen card and widget (TEAL-1388)

Both show coins. `Position::contracts` is in the coin on every venue, inverse included (converted
at the mark), so `event_link/positions.rs` always names the market's base; `contractSize` says
nothing about it. A chase's or TWAP's `size` and `filled` are in ORDER units: contracts on OKX,
BloFin, MEXC, KuCoin Futures, Coinbase dated futures and every inverse market, the coin elsewhere.
`live_algos::rows` converts target, filled and `sizeDecimals` together, and only there. Ask
`OrderMinimum::contracts` for the unit, never `contractSize != 1` (Bitrue orders are in the coin).
An inverse size needs a real price (`coin_size`: mark, last, the job's average, index, bid/ask, its
own live order); without any the answer is `unavailable`, never contracts. Convert only after the
cut to the shown rows, so a job past them cannot blank the card. The `algo:activity` event and
the older single-job read (`Activities::read`) stay in order units: the older card takes its
decimals from the phone.

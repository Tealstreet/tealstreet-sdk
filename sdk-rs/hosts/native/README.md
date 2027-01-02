# Native transport routing

`NetworkTransport::new()` connects directly. Account-backed server callers must
pass the same resolved routing plan as the JavaScript host.

A native server resolves it with `resolve::account_transport` (the hosted
account's proxy/tunnel/region defaults) and `resolve::resolve_routing_plan`, a
port of the TS resolver for the Tealstreet and direct providers with the browser
relay gate off. Its data is `src/routing/table.json`, generated from the TS tables
by `packages/safe-cex/src/transport/engine.native-routing-port.test.ts`
(`UPDATE_NATIVE_ROUTING_PORT=1`), which also writes the TS plans that
`tests/routing_port.rs` holds it to. Secondary read keys are not routed natively yet.
Hosted AsterDEX resolves `https://fapi.asterdex.com` on mainnet and
`https://fapi.asterdex-testnet.com` on testnet. Its existing account defaults keep
REST on the Japan HOW egress even with saved proxy/tunnel flags off. WebSocket
routing and the COSIGNED private-startup proof catalog are unchanged.
WOO routing inputs also carry the public `applicationId`, retaining its private
stream suffix when using the fleet relay. Hosted WOO resolves the venue
mainnet/staging REST origins before startup and passes that application ID from
account init into the routing plan. Signing admission remains registry-owned.
Hosted KuCoin Spot resolves its own `https://api.kucoin.com` REST origin,
independently of Futures' `https://api-futures.kucoin.com`. Both exact names
refuse testnet rather than falling through to a production origin.

Native HyroTrader routing resolves the TS production/challenge default
`https://sim-bybit.hyro.trade`, independently of Bybit's REST hosts, and
refuses hosted testnet with `NoBaseUrl`. The shared demo simulator is the separate
`HYROTRADER_DEMO_BASE_URL`, which the hosted server uses only for an account marked as the demo. The existing table keeps direct defaults,
the opt-in regional REST proxy and Singapore HOW for a saved tunnel flag; native
socket endpoint configuration is unchanged. This origin lookup does not provision
the HyroTrader engine's endpoint map: the server's separate unhosted refusal
remains in place, as does COSIGNED private-startup proof readiness.

Hosted MEXC resolves its mainnet REST origin to `https://api.mexc.com` through
the existing Japan proxy pool, including when the saved proxy flag is false.
Saved MEXC tunnel flags are normalized off: MEXC cannot use HOW, and an old
flag must not suppress the required REST proxy prefix.
MEXC has no sandbox: hosted testnet refuses `NoBaseUrl`, never the live alias.
Its direct WebSocket routing and COSIGNED private-startup proof catalog are unchanged.
The deployment can replace the Tealstreet hosts: `PROXY_PRIVATE_URL` sets every
whitelisted private pool and `PROXY_PUBLIC_URL` the public CORS proxy (https), and
`PROXY_TUNNEL_URL` every tunnel egress and the table routes under it (wss). Each
must name a `tealstreet.io` host, with no query; a trailing `/` is dropped. Unset
keeps the table's hosts. The exchange server reads them once at startup
(`resolve::route_bases`), refuses a malformed one, and logs the effective bases.

Hosted Coinbase perpetuals resolve `https://drb.coinbase.com/api/v2`; Coinbase
Spot resolves `https://api.coinbase.com`. Both retain the existing regional REST
proxy and provider-owned JWT handling. Hosted testnet refuses rather than using
live endpoints: the native engines do not implement the separate static Advanced
Trade sandbox. Private-startup proof readiness is unchanged.

Hosted Binance Options resolves `https://eapi.binance.com` with the existing
Japan egress policy and saved transport preferences. Hosted testnet refuses
`NoBaseUrl`; this prerequisite does not enable the engine/reference's legacy
testnet endpoint or change the private-startup proof catalog.

Hosted Kraken Futures resolves `https://futures.kraken.com`, retaining the native
engine's full `/derivatives/api/v3`, `/api/history/v3` and `/api/charts/v1` paths.
Its existing account defaults select Japan HOW even with saved proxy/tunnel flags
off; the origin lookup changes no signing headers or request paths. Hosted testnet
refuses `NoBaseUrl`: Kraken [retired the legacy demo](https://support.kraken.com/articles/360024809011-api-testing-environment-derivatives),
and the native engine maps no supported replacement sandbox. Kraken Spot and the
COSIGNED private-startup proof catalog are unchanged.

Hosted Bitrue perpetuals resolve `https://fapi.bitrue.com` through the existing
Japan HOW policy, which every saved proxy/tunnel flag and region normalizes to.
Bitrue has no sandbox: hosted testnet refuses `NoBaseUrl`. Its native public and
listen-key private sockets and the COSIGNED proof catalog are unchanged.

A JavaScript launcher instead resolves once at the account boundary, after normalizing its `ExchangeOptions`:

```ts
import { resolveEngineRoutingPlan } from '@tealstreet/safe-cex/src/transport/engine';

const plan = resolveEngineRoutingPlan(exchange, normalizedExchangeOptions, realRestBaseURL);
const routingJson = JSON.stringify(plan);
// Give routingJson to the native process alongside its engine configuration.
```

Do not serialize API credentials or proxy JWTs in the routing policy. Native
callers provide a function that obtains the current token from their account or
request context, including the exchange-server token provider's errors:

```rust,ignore
use safe_cex_native::{NetworkTransport, ProxyTokenProvider, RoutingPlan};
use std::sync::Arc;

let plan: RoutingPlan = serde_json::from_str(&routing_json)?;
let tokens: ProxyTokenProvider = Arc::new(move || {
    let account_context = account_context.clone();
    Box::pin(async move { account_context.current_proxy_token().await })
});
let transport = NetworkTransport::with_routing(plan, tokens);
let host = safe_cex_native::Host::new(engine, transport);
```

A plan describes private/public HTTP routes, required request headers, regional
HOW endpoints, socket hosts, and the feature-gated relay/fallback chain. Explicit
engine socket channels select public/private/business routes; substring rules in
the plan support older untagged effects. The engine continues to sign and emit
the venue's actual URLs and headers.

Optional `readHttp`, `readHeader` and `readPublic` fields preserve the TS
secondary client's GET-only egress. Optional `readPublicHttp` preserves a distinct
public route after the selected client removes authentication headers (Binance
Spot); absent fields retain the previous read route. The engine selects its read credentials;
this routing policy contains no read key or secret. Explicit `primary` request
hints retain the account route for definitive order lookups and independent
primary-only reads. Mutations and posted reads never select `readHttp`.

The native host applies proxy prefixes before sending, refreshes proxy tokens
per operation, preserves original request bodies, and streams HTTP results in
16 KiB chunks. A HOW request uses a dedicated tunnel connection with raw response
negotiation, supports TSB1 gzip and older text encodings, and honors automatic
IP-whitelist authentication. Token acquisition, authentication and response
handling share one original per-class deadline (60 s discovery, 30 s history,
20 s order reads/writes and other reads), capped by any explicit remaining
engine/venue budget. Startup discovery keeps its existing 90 s total; tunnel
readiness has a 30 s cap inside the original deadline. Timeout errors name the
class, budget and elapsed milliseconds. Transport recovery never replays a sent
HTTP write.

**Binance IP bans are shared by every account in the process**
(`transport/egress_bans.rs`, TEALSTREET-NEXT-EH0). A direct Binance send's 418, or
a 429 with `"code":-1003` whose body names the IP, records its egress: the venue
host and the proxy host it went through. `-1003` naming no IP can be queue overload,
a `-1015` 429 is one key's order limit, and a `/sapi/` limit is one UID's, so none
of those records anything. The ban ends at the body's `banned until <ms>` while that
is still ahead, else at `Retry-After`, else after a minute (the fleet proxy's
fallback too), capped at a day. While a ban holds, a GET to that egress is answered
here with the venue's own status and body (at most 4 KiB kept), a live
`retry-after` and `x-tealstreet-egress-hold: 1`, so the venue's rate-limit
handling runs unchanged; an account whose IO authority expired still fails as
that. Writes always go. Holding starts from the first refusal this **process**
sees; it is in memory only, and another process on the same machine (the candle
server) keeps its own. This process's own address holds on any ban. A proxy pool
holds only when at least three of its named IPs refuse at once, and then only until
the first of them frees up: that is a fallback for a fleet not yet running its own
Binance IP hold, or just reloaded (which clears it), since each fleet proxy holds
its own refused IP and the load balancer picks a node per request. A pool refusal
that names no IP is not attributable and is dropped. Tunnelled sends are left to
the tunnel's own policy.

The tunnel may ask a signed-in HOW socket for a newer token shortly before the accepted
one ends (`src/how_sign_in.rs`). The socket then looks for one every 250 ms through the
account's own token provider and signs in with it on the same connection. The old token
serves until then; requests already sent keep their answers, and new ones wait only for
the tunnel's answer to a sign-in. A refused newer token is tried once and the old one is
sent again. Once the sign-in has ended, readiness waits for a newer token. A request the
tunnel answers with exactly `Unauthorized: Please authenticate first` was never forwarded,
so it is `NotSent`; any other lost answer stays unconfirmed. Neither is sent again here.

Private socket relays hide tunnel authentication and report open only after the
upstream is ready, under a 15-second deadline. Per-feed silent connections
advance the sticky candidate chain, matching the SDK's `WsDirectFallback`.
Resolved policy supplies initial silence, exact ignored messages and real URLs
that stay direct. Protocol recovery hints prefer a declared fallback; stable
feed identities isolate sockets that share a role and URL. Other decoded venue
messages reset the silent streak. The native TLS WebSocket upgrade uses
HTTP/1.1; Tealstreet upgrade and REST headers come from the resolved policy.

Typed WebSocket writes reserve the writer and check socket readiness before
claiming. Release hooks and IO-authority callbacks run outside the socket-state
mutex. The synchronous handoff then checks the same socket epoch and readiness
again. Retirement, replacement or lost authority during admission aborts the
reservation as `NotSent`. Pacing, nonce release floors and write fences advance
only with the physical handoff; signing-release observers run afterward with the
socket mutex unlocked. Claims are never replayed. Callback panics propagate,
while writer retirement and driver cleanup tolerate poisoned socket state.

Paradex signs through its trusted local Stark provider: `build` consumes the
account key in trusted setup and seals the provider's public key. There is no
delegated payload-signing callback; a private Paradex account with an external
signer refuses. Paradex `/auth` always goes direct; ordinary requests retain the
resolved account route.

# Network frame server

`FrameServer` runs one preconfigured `Host` per account, on a tokio `LocalSet`.
Accounts start independently of client arrival, and keep running after the last
client disconnects. The embedding application supplies each venue engine,
credentials, transport/routing plan and account token. The library can register
heterogeneous venues with `add_account`, or by venue name with `add_venue`,
which builds the engine through `safe-cex-venues` from the same options JSON the
wasm host accepts (the default `venues` feature). It does not accept account
creation or credentials over the client protocol.

For migrated dispatch-signing families, prefer opaque credential refs plus a
provider injected with `Host::with_signer` or `add_venue_with_signer`. The local
provider owns the keys; engine/venue options retain refs only. `add_venue` still
normalizes legacy credential inputs through trusted setup until cutover callers
migrate. Neither registration method adds credential setup to the client wire.
See [the signer contract](../../../docs/plans/RUST_SIGNER.md).

Each account actor also keeps a bounded, memory-only ledger of the order
identities its own clients placed, read through `AccountHandle::placements`
(poison-safe `own_placements::lock`):

- **Receipts.** Engine-generated client ids from `PlaceOrders` dispatch receipts,
  on the symbols the command was checked against. A command the venue
  definitively refuses (`notSent`, or `rejected` with no accepted leg) forgets
  them; an Unknown outcome keeps them.
- **Caller-chosen client ids** never claim: a venue may report a duplicate as
  Unknown (Bybit, BingX, BloFin), and a closed id can be reused by another
  order. Only the venue's own native order id from a proven placement claims.
  A completion's ids are recorded only for a single-symbol command, and never
  an id equal to a caller id; a failed batch claims only the legs the venue
  proved placed, matched by client id to their receipts, never by row index
  (a client id sent on two symbols matches neither). Binance spot and
  portfolio margin and GRVT key orders by client id, so their completions
  carry it; their acks send `Notice::PlacementNativeId` with the native id
  instead, and an ack without one records nothing. Their fills send
  `Notice::OrderNativeId` with the fill's own id, applied before that fill's
  frame reaches the fill tap, which resolves each fill's native id when it
  records it (`OwnPlacements::resolve`): two orders under one client id stay
  two notifications with two keys. **Coinbase** (`coinbase`, `coinbasespot`) answers a repeated
  client id with the existing order's id, which may be another login's, so no
  caller-id placement claims there at all (`set_idempotent_client_ids`).
- **Amends** recognize a native-id prefix only for a fixed full-position SL/TP
  synthetic row whose native placement proved that kind and closing side;
  ordinary underscore IDs confer no ownership. They record their receipts and completion ids (Hyperliquid's
  `{orderIds, clientOrderId}` replacement, BingX's new id, OKX's unchanged id)
  only when the amended row's id or client id is already recorded; an id-only
  amend whose id names rows on two symbols records nothing.
- **Triggered children.** A venue's `Notice::OrderTriggered` adds one (an OKX
  stop's `ordId`, a Binance futures algo's `ALGO_UPDATE.ai`) when the algo it
  names, by id or client id, is already recorded.
- **Joined orders** (AGT-333). OKX completes a full-position leg that joins a
  held algo with that algo's id, and the joined `oco` then carries two logins'
  legs under one `algoId`; a triggered child names only that id, never which leg
  fired. So neither login claims a cross-login joined algo's children (both are
  notified):
  - The joiner: a completion id naming a row already open on its symbol at
    dispatch, and not this login's, records nothing (`held_rows`). A held leg
    row (`{algoId}_sl`) matches its native id; that only ever withholds.
  - The placer: whenever order rows change, `observe_legs` notes this login's
    own leg rows, known by native id, client id or parent (a lost OKX ack can
    leave only the receipt's `algoClOrdId`). Fixed full-position SL/TP rows
    retain their trigger price and closing side as well as their kind.
    A new leg or a changed price outside this login's own command makes the
    algo joint. This catches a same-kind leg swapped while the view missed
    its deletion, and another login's re-price after an own join (TEAL-173).
    During an own command, each observed change stays provisional: children
    are unclaimed until `settle` checks the completion's algo id, whether it
    was joinable at dispatch, and the command's exact kind, side and trigger
    price. Intervening foreign prices remain evidence even if this login's
    price appears before the ack. An explicit own full-leg amend supplies the
    same evidence; command prices use the market's tick adjustment. Another
    pending own command can still prove its changes, so an unrelated completion
    does not reject them. Provisional prices are matched after the last eligible
    pending command ends. Each transition keeps the highest command ID dispatched
    when observed, including already acknowledged commands; a later dispatch
    cannot explain an earlier foreign change.
    Only pending commands within an observation's cutoff defer its settlement.
    Repeated transitions remain separate, each requiring its own command proof.
    Ambiguous repeated prices are matched across the full sequence. A bounded
    journal retains acknowledged proofs and accepted observations while any
    proof window remains live. Expiry is checked at each observation's time:
    old proofs still explain old rows, and cannot explain new rows after expiry.
    Pending batches snapshot in-time proofs and retain their journal through
    settlement, even when a later acknowledgement outlives those proof windows.
    Later rows can disambiguate a prior equal-price assignment without reusing a
    proof or admitting a later dispatch. This also covers all-ack-first edits. Search exhaustion makes the algo joint. Ack-first edits retain individually expiring prices;
    observing a newer price consumes older expectations for that leg. Repeated
    prices retain separate command expectations, matched in order; a proven
    row-first edit also consumes superseded ack-first expectations. Each command
    retains its actor ID and the commands pending when it was dispatched: a
    proven edit supersedes only commands already completed before its dispatch.
    Overlapping own joins retain evidence in either apply/ack order; a delayed
    completion cannot revive a causally superseded price. A repeated-price
    expectation also survives intervening commands still pending at its dispatch,
    even before those commands have acknowledged.
  - Each placement identity retains what one native order it sent could carry
    (`leg_kinds`): its stop/take-profit/trailing kind and non-zero attached
    SL/TP, or a same-side full-position (`amount: 0`) SL and TP merged as an
    `oco` (one merged group per symbol and closing side, avoiding a Cartesian
    expansion of a batch's prices). A first look is joint unless all legs fit one group; full SL/TP
    rows also require that group's side and trigger prices. Full orders with
    attached legs do not fit full rows (BloFin's attached rows have size -1).
    OKX `_sl`/`_tp` and BloFin `__stop_loss`/`__take_profit` read as SL/TP;
    a sized reduce-only OKX `trigger` may read as either kind. Trailing levels
    are not fixed-price ownership evidence.
  - An ack-first own join expects only the kind, side and price it sent, for
    one minute (`OWN_JOIN_WINDOW`). It accepts no different-price leg added
    after an in-flight delete. A wholly absent algo keeps its last non-empty
    price baseline through a resync, while remaining unavailable to new joins;
    unchanged returning rows stay owned, and changed returning prices do not.
    Deleting the other leg, or an old-price version
    of the expected leg, preserves this expectation, restoring own claims for
    both delete/join races. A row already proven during the command leaves no
    further expectation. Deleting a provisional changed leg makes it joint.
    Joint status persists while the algo stays recorded; its children link
    to nobody through native id, row client ids or parents.
  - Price evidence cannot distinguish a foreign replacement at the exact same
    price and side, or a foreign join/re-price whose intermediate price was
    never observed. Such indistinguishable changes have no ownership proof.
    OKX-generated triggered-child `clOrdId` values do not identify the algo's
    placing login; ownership depends on the `OrderTriggered` link.
- **OKX TP/SL legs** placed with an order are their own `order-algo` writes,
  never `attachAlgoOrds`, so each leg's `algoId` is in its completion and the
  child its trigger creates links as above (`tests/own_placements_okx.rs`).

Every identity is keyed by its symbol (venue ids repeat across symbols) and
expires 24 hours after it was last recorded (`own_placements::RETENTION`); a
resting order older than that is unclaimed. Matching is exact, never by leg
suffix. It is how a host says which of a shared venue account's orders it placed
(the exchange server's fill claims, AGT-196); a miss proves nothing, and it
grants no command authority. The notice never reaches clients and does not
exist on WASM.

Register engines before sending them any commands, including subscriptions. All
commands must enter through the server so its internal IDs cannot collide with
pre-existing venue jobs. Registration rejects an engine that has received any
command. Store seeding and command-free startup are allowed.

Run the Binance example with an opaque base64url-style token in
`FRAME_SERVER_TOKEN`:

```bash
cargo run -p safe-cex-native --example frame-server
```

It binds `127.0.0.1:9001` by default (`FRAME_SERVER_BIND` changes this). Optional
`BINANCE_API_KEY` and `BINANCE_API_SECRET` together enable private account access;
without them it is public-only. Ctrl-C shuts down the listener, clients, account
actors and timers. TLS termination, application sessions, credential provisioning,
process supervision and production routing remain the embedding deployment's
responsibility. Use `NetworkTransport::with_routing` for accounts whose resolved
policy requires a proxy; the simple example uses the direct transport.

Connect to `/accounts/<id>` with `Authorization: Bearer <account-token>`. Browser
clients, whose WebSocket API cannot set that header, send subprotocols:

```ts
const ws = new WebSocket(url + '/accounts/binance', [
  'safe-cex-frame.v1', 'bearer.' + accountToken,
]);
ws.binaryType = 'arraybuffer';
```

The upgrade response echoes only `safe-cex-frame.v1`. Tokens are ASCII HTTP
protocol tokens (base64url without padding works), nonempty, unique per account,
and never accepted in query strings. A token grants full state and command
access to its account; book subscriptions govern upstream interest, not a
security filter between clients sharing an account. Terminate TLS before using
this protocol across an untrusted network.

The first binary message is a full SCXF snapshot. Subsequent binary messages are
ordered flush frames; `BOOK_DELTA` is enabled on these engines. Apply each frame
once, in order through the shared `FrameApplier`. A connection establishes the
current shared flush boundary before taking its snapshot, so late arrival cannot
lose a level that subsequently reverts. Reconnect always starts with a new full
snapshot; never retain a previous connection's delta baseline.

Send the exact same JSON command objects as `WasmEngine.command`, for example:

```json
{"op":"subscribeOrderBook","symbol":"BTCUSDT"}
{"op":"fetchCandles","command":1,"symbol":"BTCUSDT","interval":"1m","limit":100}
```

Polling configuration uses the same host-input decoder as WASM:
`{"op":"setPollScale","scale":2,"ceiling":10000}` scales each venue poll's own
cadence (2x slower here) and bounds slowed polls at the optional `ceiling`
milliseconds unless a native cadence is already slower; `scale: null` pauses
optional polling. Zero, negative, missing or wrongly typed values are rejected. Configuration has no command ID or result and
applies to the account, including other connected clients. Very long future
timers remain cancelable even when their deadline exceeds the system clock.

All trading, account and query variants use the shared typed decoder; individual
venues still reject operations they do not implement. Text
responses have `type: "done"`, the caller's `command`, and either `result` (a
JSON string, as in the WASM host) or `error`; a structured failure adds
`detail` (`engine/src/error.rs`) beside the unchanged `error` text. IDs need only be unique among that
client's pending commands; the server allocates separate internal IDs. Duplicate
pending IDs and resource-limit failures produce `type: "error"` (with `command`
where known). Malformed JSON and binary commands produce an error without venue
side effects. Diagnostics (`type: "event"`, `level: "debug" | "info" | "warn" | "error"`,
`code`, `message`, optional `fields`), `type: "deactivate"`
and `type: "startupFailed"` (with `detail`) notices go to all clients of the
account. `type: "accountAuth"` credential evidence goes only to clients that also
offered the `safe-cex-frame.account-auth` subprotocol, because earlier v1 clients
close on an unknown notice; the response still echoes only `safe-cex-frame.v1`.
Results go only to their requester.

Repeated book/candle subscriptions are idempotent per client, and the venue sees
only first-subscribe/last-unsubscribe transitions. Another subscription to a live
book requests a full BOOK baseline on the next flush. Ticker interest is the
union of clients' explicit symbols; an empty set means all symbols, matching the
existing command contract. Disconnect releases interest. No-client ticker
interest restores the engine default. All clients still receive the account's
shared frames.

`ServerConfig` bounds connection count, clients per account, outbound queue depth,
message/frame size, subscriptions and pending commands. Default flush cadence is
60 ms, matching the existing worker book cadence; default inbound JSON limit is
64 KiB and outbound frame limit is 16 MiB.
Symbols are at most 256 bytes and candle intervals at most 64. A slow peer is
canceled when its outbound queue fills; messages are never silently discarded.
Socket upgrade/write/close operations have a deadline. An oversized outgoing
frame disconnects affected clients; deployments must choose a frame limit large
enough for their full account snapshot. Limits cover current interest and all
pending engine jobs, including orphaned jobs whose client has disconnected.
Orphan IDs remain reserved until the venue finishes: disconnect never cancels or
replays a potentially submitted trading write. A permanently stuck venue job
therefore continues to occupy a bounded slot. Exhausted internal IDs fail closed
rather than wrapping. The server never retries client trading commands.

`AccountHandle::begin_disposal` binds the first disposal cause before host-owned
algo cleanup, without stopping the actor's I/O. `dispose`, normal termination
and actor drop record an ordinary stop when no cause is bound. Cloned handles
share that one-time record: late releases cannot relabel a stopped actor as a
planned move. `disposal_cause` reads the original cause after cleanup as well.

Diagnostic codes are stable; messages are display data. Engine and host-origin
warnings use the same event envelope. Warn+ is written to stderr without a
client. Deploy safe-cex-server's event-aware NativeFrameSession before native
clients rely on Info+ venue events; older sessions reject the envelope. This
library change does not deploy the server.

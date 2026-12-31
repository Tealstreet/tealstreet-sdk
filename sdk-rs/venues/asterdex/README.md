# AsterDEX socket recovery

Public and private sockets use the engine `Supervisor` for a 10-second connect
and token-acquisition deadline, a 20-second receive watchdog, and capped
exponential reconnect with deterministic jitter. Opening a connection does not
reset failures; a stable session does. Both sockets retain their native
`LIST_SUBSCRIPTIONS` heartbeat every five seconds.

Private recovery obtains a new listen key. Retiring a session cancels its
30-minute keepalive and invalidates pending key and keepalive responses by
session epoch, so an old failure cannot close a replacement socket. Account
reconciliation and retained public subscriptions keep their existing ownership.

## Hosted and delegated signing

V1 HMAC and V3 API-wallet accounts support RemoteSigner without an origin
secret. V3 resolves from the public main-wallet (`auth.userAddress` or
`applicationId`) and API-wallet (`auth.signerAddress` or `key`) addresses, or an
explicit `extra.asterdexApiVersion`. The API wallet is Aster's delegated agent;
the main wallet remains the account owner. Secondary read agents use the
device's secondary slot. Address setup proves each signing wallet before the
engine allocates its address-bound, monotonic microsecond nonces.

The device wire has three formats: `asterdex-address` selects a public wallet;
`asterdex-hmac` signs exact V1 query bytes; `asterdex-wallet` carries a closed V3
request statement. Both request formats select primary or secondary custody
and return the public credential plus signature atomically. Opaque refs and
private keys never cross this wire. V3 statements bind method/path, ordered
business parameters, main wallet, API wallet, nonce, network and clock. The
device rejects foreign accounts/networks, unsupported endpoints, unknown fields
and clock differences over 30 seconds, then derives EIP-712 `Message.msg`
digests itself for every V3 request. Native apply verifies the statement commitment and recovered
signer before releasing the exact local wire signature.

PayloadSigner supports V1 canonical HMAC payloads with REST-only lifecycle.
The native account loads and polls balances, positions and orders, including
fresh position commands, without registering a private feed or creating,
renewing or reconnecting a listen-key session. WS signing stays refused.
Private V3 PayloadSigner is `unsupported` / `notSent`: its HMAC-only callback cannot
derive account-bound wallet signatures or prove the wallet address. It requires
RemoteSigner wallet custody instead. Explicit public-only construction ignores
delegated callbacks and credentials for both API versions and retains no signing authority.
Generic HTTP signing captures remain V1
only; V3 native REST requests use the structured wallet protocol above. Aster
has no independent WS login signature: signed listen-key creation/keepalive
authenticates the private socket. A generic WS HMAC login remains refused.

| Signed operation     | Endpoints, relative to `/fapi/v1` or `/fapi/v3`                                                                           |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| Account and reads    | GET `account` (V1 uses `/fapi/v4/account`), `positionRisk`, `openOrders`, `order`, `leverageBracket`, `positionSide/dual` |
| History              | GET `allOrders`, `userTrades`, `income`                                                                                   |
| Trading and settings | POST `order`, `leverage`, `marginType`, `positionSide/dual`; PUT `order` (V3); DELETE `order`, `allOpenOrders`            |
| V3 controls          | GET/POST `stpMode`; GET `builder`, `agent`                                                                                |
| Private WS session   | POST/PUT `listenKey`                                                                                                      |

A history row the parser refuses fails the whole read as `Malformed Aster
<axis> history response: <cause>`. The cause is closed: a field name and its
JSON kind, an unmapped `status` venue code, or the bounded-fills rule the
row broke. Row values never enter it (Sentry TEALSTREET-NEXT-EDM).

Order history reads a `LIQUIDATION` row (Aster's forced close, a limit IOC at
the bankruptcy price) as a `limit` order, as Binance and Lighter do. A well-formed
order row of any other unmapped `type` is left out. The read then finishes
INCOMPLETE (`coverageGap`), so callers never record that range as covered, and
one `ROW_SKIPPED` warning names the first such code. A read that fails or
retries reports no skip. Unknown statuses, missing fields and bad decimals still
refuse the read (Sentry TEALSTREET-NEXT-EMD).

A V3 LIMIT amend is one native `PUT /fapi/v3/order` (symbol, orderId, side, the
order's whole quantity and price). Aster documents that a modify failing
PRICE_FILTER, PERCENT_PRICE or LOT_SIZE "will be rejected and the original order
will remain", so a refusal reports `Your <symbol> order was not changed: <venue
text>` and the order stays resting; a cancel-replace there lost the order to the
mark-price band (Sentry TEALSTREET-NEXT-ENF). A modify that asks for the price and size the
order already has, once rounded, is done when Aster answers `-2033` ("invalid order
modification", undocumented); any other `-2033` is a refusal. A modify answer whose status is
CANCELED/EXPIRED/REJECTED reports that the order ended instead of moving; an
unreadable answer or a 408/5xx stays Unknown and is never resent. A V1 limit
amend is refused `notSent` before any write: Aster retired the V1 order routes,
and only V3's modify keeps a refused move resting (TEAL-245). Market stops use
cancel, order proof and replacement placement; other kinds are refused unsent.
V1 requests sign a
fixed 20,000 ms receive window. Every authenticated V3 request signs the exact
query as a network-specific EIP-712 `Message.msg`, with a microsecond nonce and
no timestamp/recvWindow fields. The old endpoint-specific EIP-191 branch is retired.
The current API permits nonce times within 60 seconds of server time; engine
nonce custody and the stricter device clock guard remain unchanged. Clock recovery rebuilds and
re-signs a request once with a fresh stamp/nonce. Ambiguous released writes
remain Unknown without replay; callback refusal before release is NotSent.

V1 private startup GET reads retain their existing single re-signed resend for
`-1022`. During unfinished primary-key startup, a final numeric or string-coded
rejection reports `AuthInvalid` through the existing startup guard, matching
legacy credential validation. A successful resend can finish
the read. Timestamp recovery and trading-write retries retain their existing rules.
A V3 account signature refusal terminates unfinished credential validation.
Aster removed the V1 futures API from its docs on 2026-11-02 and now answers the
V1 order routes (`openOrders`, GET/POST/DELETE `order`, `batchOrders`,
`allOpenOrders`) with an HTML 404, while V1 `account`, `positionRisk` and
settings routes still answer. An envelope-less 404 on the V1 `openOrders`
startup read therefore reports `AuthInvalid` at once, naming the V3 API wallet
key as the replacement, instead of retrying until the host's start deadline
(Sentry TEALSTREET-NEXT-C0W/EGX). A 404 on any other V1 read, whose route
still serves, and every V3 404 keep their ordinary retry. A V1 order write
(place, cancel, cancel-all) answered by that 404 never reached an order handler,
so it is a refusal carrying the same text, never Unknown and never resent; its
V1 leverage, margin and mode writes keep their classification. Adding a V1 key
is refused by `validateAccount` before any engine starts.
V1 signature refusals and V3 `-1022` report
`Aster API key signature rejected: re-create the key (V3)`. V3 `-1000` with
`Signature check failed`, `Nonce used`, or Aster's device-time refusal instead
refreshes server time. A read re-signs once, using the existing calibrated nonce
clock; a trading write is never retried for these responses. On mainnet, an otherwise valid account read with a nonce 120 seconds
old or ahead returns `Signature check failed`; an order returns the explicit
device-time refusal. Neither proves a bad key or different signed bytes
(Sentry TEALSTREET-NEXT-EDN). A repeated refusal is typed `Rejected`, retains
the native code/message, and asks the user to check the device clock and API
wallet. Writes with the known signature/device-time refusal also return this
typed error without a resend. `Nonce used` remains Unknown for writes: an earlier
delivery may have executed, so its uncertainty fence stays in place.
An unfinished account validation ends with that typed error; position-mode
retries stop too. A 429/5xx or lost write never authorizes a resend.

Startup and five-minute server calibration already apply to every V3 signing
path, including background account reads. A delayed background timer or a
clock discontinuity can precede the next periodic sample; the first nonce
refusal now forces a new observation instead of treating the key as invalid.
The affected user's precise clock history is unavailable. Recovery never
lowers the engine's address-bound nonce sequence: an earlier future nonce can
therefore remain outside the window after calibration, and the bounded retry
then returns the same typed error rather than looping.

Position-mode
refusal is terminal for that account configuration: no retry timer is armed,
and placement remains held because its mode is still unknown. Listen-key POST/PUT failures retain their independent socket
recovery and do not terminate pending credential validation.

Native fixture custody compares every real signing graph with the device codec,
covering reads, ordinary/protective writes, cancel/amend, listen-key lifecycle,
clock recovery, refusal and Unknown. The reducer's synthetic `/probe` is outside
the device endpoint allowlist and retains its local control. Independent ethers
vectors pin V3 EIP-712 signatures on both networks; actual WASM fixtures exercise V1 HTTP parity,
V3 vectors, keyless startup/WS, secondary custody and redacted failure paths.

## Entry-cancel TP/SL cascade (TEAL-181)

After a proven unfilled entry cancel, failed leg cancels continue bounded
independent sibling cleanup, including transport loss and HTTP 503 Unknown
(TEAL-362; `sdk-rs/README.md`). The original Unknown journal row remains and its
cancel is never resent. Unresolved and unchecked legs retain manual-check warnings
at the deadline; confirmed sibling cleanup removes its own warning.

Attached SL and TP are standalone reduce-only `STOP_MARKET` and
`TAKE_PROFIT_MARKET` orders, and Aster leaves them open when their entry is
cancelled (checked live on 2026-12-02). Under TEAL-19 option c, cancelling an
entry that has not filled at all also cancels its legs; a partly filled entry
keeps them unchanged. The design follows OKX's (`../okx/README.md`,
"Entry-cancel TP/SL cascade") and BingX's.

**The link.** A single-lot bracket shares one client ID stem: `tslk` and 24
lowercase hex characters. The entry's `newClientOrderId` adds `e` and a mark
naming the legs it was placed with (`b` both, `s` stop-loss, `t` take-profit);
each leg's adds `s` or `t`. This venue refuses caller client IDs and sends no
other client ID, and Aster's generated IDs are 22 characters, so nothing else
has this shape. An edited leg's replacement keeps its leg's ID: Aster accepts a
client ID again once its order is cancelled, and a query by it returns the
newest order (checked live).

**The cascade.** Only cancels by order ID cascade; cancel-all already cancels
every order on the symbol. Aster cancels already run as one serial Plan, so for
each linked entry with no fill in the store the same command then, after all of
the caller's own cancels (a cascade call that fails ends only cascade work):

1. takes the cancel reply as proof when it is the entry's own row with its
   linked client ID, `CANCELED` (or `EXPIRED`) and `executedQty` 0. A fill above
   0 ends the cascade: the legs stay, though a row still live (such as
   `PARTIALLY_FILLED`) leaves the entry's cancel unconfirmed;
2. reads back an already-gone entry (`-2011`) or one whose reply has no row
   (`GET order?orderId`) and decides the same way;
3. reads each leg the entry names by its linked `origClientOrderId` and cancels
   it only if Aster reports it `NEW` or `PARTIALLY_FILLED` (a row without a
   status proves nothing), with the exact linked ID, the entry's symbol, the
   leg's order type, the exact opposite side (`BUY` or `SELL`), and
   either `reduceOnly` or the entry's hedge position side. A leg the caller
   also cancels is read after that cancel. A leg Aster reports `FILLED`,
   `EXPIRED` or `REJECTED` is no longer open. One it reports `CANCELED` is
   no longer open only if this command's own cancel of that order ID answered
   with its row in a terminal state; otherwise an edit, from this client or
   another, may have cancelled it and still be placing its replacement under
   the same link, so the leg is named (below).

A leg read live that this client had marked cancelled (an earlier cancel
answered without its row, such as `{}`) is shown open again, so later stream
frames and snapshots reach it. If that earlier cancel was the caller's own in
this command, its `elements` row becomes Unknown instead of Applied. The same
holds when the leg read doesn't prove that order ended (a failed read, `-2013`,
or any other unconfirmed answer), matched by the leg's client ID; a read that
proves it ended leaves it settled. A leg Aster's own stream reported ended is
never shown open again: its frame replaces this client's provisional cancel. A
leg's link is remembered from its placement acknowledgement too, so a caller's
cancel before the store sees the leg is still matched.

The link comes from the entry's store row, or, until the store sees the order,
from its placement acknowledgement, so an entry known only from its
acknowledgement still cascades. Such an entry's side comes from its proven
row. Legs come from Aster, not the store, so a cancel from any
client (web, mobile/hosted, CLI) finds them. The reads run in the Plan under
the account's read credential.

Apart from the residuals below, nothing is left open silently. Each of these
ends the command naming the entry or leg that "may still be open":
- a refused leg cancel, naming the leg's order ID and Aster's reply, or an
  accepted one whose reply isn't that leg's own row in a terminal state. That
  one is Unknown, and the leg's row stays live for later stream frames and
  snapshots; a reply row naming another order changes nothing. An already-gone `-2011` reads the leg's link once more, since
  an edit may have replaced it under the same ID: a live replacement is
  cancelled too, and a second `-2011` names it;
- a leg read `CANCELED` that this command's own cancel didn't prove ended,
  on the first read or the re-read, since an edit cancels first and its
  replacement may still be on its way. A leg the user cancelled earlier by
  hand is named too; the row's `updateTime` doesn't separate the two, since
  an edit's cancel can land before this command starts while its replacement
  is still in flight;
- an entry not proven cancelled unfilled, or a failed read-back;
- a named leg Aster has no record of (`-2013`): the entry names it, so it was
  placed or its placement may still be in flight, and an absence never proves
  it gone;
- a leg row that fails the checks above, or is in an unknown state;
- a lost read, or a lost, engine-sealed or natively Unknown (`-1007` and the
  like) cancel, which keeps its Unknown outcome. A cancel never sent is
  refused: its entry and legs stay as they were;
- a cancel reply that reveals a link the store and this client never knew, or, for
  an unfilled entry whose client ID neither knew (including an order absent
  from the store that this client didn't place unlinked), a successful reply that
  doesn't rule a link out with the entry's own row carrying a plain client ID
  or a fill. Aster's rows always carry `clientOrderId`, so ordinary cancels are
  unaffected.

Every terminal, including an engine-sealed one, also names earlier unresolved
legs. Past about 3.5 KB of detail it lists the linked entries instead,
including those only their cancel reply linked, ending in "and N more". The cascade's reads and leg cancels add no `elements` rows.

Entries placed before this change and split entries (above the lot maximum)
have no link and keep today's behaviour.

**Already gone.** `-2011` "Unknown order" does not say whether the order filled, so a plain
cancel ends as the order's own status says (`GET order`, weight 1; TEAL-1262, "A cancel that finds its order already gone" in `sdk-rs/README.md`). A linked
entry's read-back above serves as that read.

**Residual.** An unfilled linked entry whose store row carries no client ID,
cancelled elsewhere first, answers `-2011` with no row to read the link from,
so a command whose entry proves cancelled succeeds without naming its legs, as BingX's
ruling 5 accepts.
Aster's order rows always carry `clientOrderId`, so this needs a row that lost
it. Software outside this SDK that places a reduce-only conditional order on
the opposite side with the exact linked leg ID would have that order cancelled;
this SDK never gives orders caller IDs on Aster. A leg replaced outside this
SDK (the Aster UI, or a client from before this change) takes a fresh client ID,
so a later entry cancel finds the original leg ended and leaves the replacement,
in the same class as these residuals. An edit of a linked leg, from any
client, is named whenever the cascade's read finds the cancelled original and
caught by the `-2011` re-read when it lands after that read.

**Live check** (team V3 key, 2026-12-02, XRPUSDT, this branch's WASM):
- a full bracket (twice) and an SL-only bracket each lost every leg when only
  the entry was cancelled;
- each result was confirmed by REST reads of every order and by a fresh engine;
- a control run on the unchanged build left both `STOP_MARKET` and
  `TAKE_PROFIT_MARKET` open.

# Legacy write parity

Split lots, batch rows and separate entry/SL/TP children retain the legacy
TypeScript driver's partial placement behavior. Rejected elements do not stop
later writes. Caller client IDs are checked across the batch before I/O, while
algo capacity is checked per intent without a cumulative batch reservation.
Cancellation batches continue after a refusal; a refused single cancel in an
amend prevents its replacement. Accepted placement IDs survive partial failures.

The shared write-plan types report indexed placed, applied, refused and uncertain
outcomes on terminal failures. They do not gate payloads or decide continuation.
Engine-owned transport ambiguity still seals writes under its existing custody
rules. No new validation or retry policy is introduced here.

Known legacy limitations remain: a split tail or later row can be refused after
an earlier write takes effect, and an entry can succeed without both protective
children. A replacement can fail after its original order was canceled.

The class-A restore kept pending policy is the inherited Rust exception: after
a confirmed protective cancel and a definite replacement refusal, its existing
single put-back is unchanged. Legacy TS `updateOrder` has no corresponding
restore; this exception follows the lead's explicit HOLD/no-removal instruction.

Evidence: `packages/safe-cex/src/__tests__/reference/asterdex/asterdex.exchange.ts`
lines 742–867 (per-intent checks and splitting), 955–997 (placement and batch
continuation), and 1000–1081 (cancel-replace and cancellation fan-out).

Stop-after-Unknown is a recorded TS parity exception (Sean/daxx, 2026-11-08).
An uncertain row ends the action with its placed/applied prefix, Unknown row
and unsent suffix in the journal, standard Check Open Orders guidance and a
`write.unknown` event for venue-decoded failures. Telemetry for engine-sealed
Unknown is pending an engine hook in a later engine PR; halt, canonical engine
wording and journal coverage remain pinned. Definite refusals keep the TS
continuation behavior.

## Stop-entry brackets (AGT-115)

`plan_place_inner` builds stop-loss/take-profit legs only after a limit/market entry, as
the TS reference does. Any other entry with a non-zero attached leg used to be placed with
its legs cleared; the whole command now refuses before any write with the engine's shared `stop_entry_legs_refusal` copy.

## Causal open-orders read (TEAL-1006)

`refreshes_orders` is true: every accepted `openOrders` read commits an account cover.
[GET openOrders](https://github.com/asterdex/api-docs/blob/master/V3(Recommended)/EN/aster-finance-futures-api-v3.md)
without a symbol lists the whole account in one answer (weight 40, no paging or limit
parameter), and its documented example row is a `TRAILING_STOP_MARKET`, so stops are in it.
A failed read, a row that does not map, a listed order whose end Aster already reported, and
any order change or placement answer while the read was out all leave it without a cover.
Untriggered legs of a venue strategy order (OTO/OCO) are readable only by strategy ID, so
they are outside this read; this SDK places none.

The cover speaks only for markets the client carries: an order on any other market neither blocks
it nor is claimed absent. A row naming no market leaves the read without one.

## Hedge leg on order rows (TEAL-487)

Hedge rows report `reduceOnly: false`, so every open-order and stream row carries Aster's own
`positionSide` / `ps` as `Order.positionSide`: `LONG` or `SHORT` only, else unset. Contract and
frame bits: `sdk-rs/venues/binance/README.md` "Hedge leg on order rows".

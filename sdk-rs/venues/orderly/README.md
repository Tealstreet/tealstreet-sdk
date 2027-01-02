# Orderly perpetuals

One venue crate serves KodiakFi, WOOFi, Mode, and
What Exchange through `Options::broker`. Both EVM mainnet and testnet use
Orderly ED25519 keys; `application_id` is the account ID for private requests.
The public-only default is Orderly's common WebSocket application ID.

Private provider injection remains closed until Orderly's managed write
migration. The registry refuses it with typed `Unsupported` and `NotSent`
before engine construction or signing. Captured public `publicMode` intent
takes precedence over the legacy `publicDataOnly` flag and discards injected
provider/refs before validating unused signer material. Local key construction
retains its native write path and private startup pending/complete tracking.
Hosted RemoteSigner and PayloadSigner admission also remains closed.

Broker-suffixed native contracts retain their suffix in SDK symbols, for
example `PERP_XLM_USDC_mythos` becomes `XLMUSDC_mythos`. Private positions
retain distinct cross/isolated IDs. A selected margin mode controls settings
and leverage writes without discarding positions in the other mode.

Every order names its margin mode, and it is never a guess (TEAL-1489). `GET /v1/client/margin_modes` lists
every symbol, so a symbol missing from a complete list is on Cross, Orderly's documented default. When that
read failed, or a symbol's row was unusable, the first order, leverage change or leverage read on it reads the
list again. It waits at most 5 s, then is refused unsent. Closing a side's only position uses that position's
mode and does not wait.

Funding topics use separate sockets with at most 90 subscriptions each. The
main socket reserves three aggregate topics and supports 97 distinct book or
candle subscriptions in total. Exceeding that capacity logs an explicit error;
unsubscribing frees capacity. Every socket has a handshake timeout and a
heartbeat watchdog.

Caller IDs must be ASCII, at most 36 bytes, without line breaks or a leading
hyphen. IDs on split orders, brackets or conditional orders fail before any
write, because the native API cannot preserve the caller's requested identity
across those operations. Native order IDs remain exact decimal strings.

The lots of a split order add up to exactly the order (TEAL-1400): `ceil(amount / max)` lots, then the modulo
remainder. Steps that do not divide evenly go one each to the first lots, and a remainder below the minimum is
spread over them: 26 with a maximum of 5 and a step of 1 sends `[5, 4, 4, 4, 4, 4, 1]`. More than 10,000 lots is refused.
Reference: `packages/safe-cex/src/__tests__/reference/orderly/orderly.exchange.ts:1073-1106`.

Standalone stop-loss and take-profit orders accept the app's `triggerPrice`
when it equals `price`; differing trigger and execution prices and opening
conditional orders remain unsupported. Every standalone SL/TP is sent as the
position's `CLOSE_POSITION` leg, so amount 0 asks for that whole-position stop
and skips the market minimum (TEAL-956); other amounts keep it. Replacing full-position protection
rebuilds only proven `POSITIONAL_TP_SL` / `CLOSE_POSITION` siblings, retaining
the opposite leg. External trailing stops and quantity-based `TP_SL` orders
remain independent and are neither canceled nor rewritten. Mixed or contradictory
parents fail before any write. A rebuild whose POST is refused after its old pair was
cancelled re-posts that pair at its own prices once (an `orders.replaced` warning naming
what it put back; the command still fails as `rejected`, since nothing changed). A refused put-back raises
error-level `child_leg.failed`, and the notice and command error
name every leg it lost (the trader's take profit too). An Unknown rebuild is never put back (TEAL-956).

Cancelling one leg of a `POSITIONAL_TP_SL` pair never cancels the pair (TEAL-1546). `PUT /v1/algo/order` on the root
with that child's `is_activated: false` switches it off, as Orderly's own web SDK does (`cancelTPSLChildOrder`), and the
other leg keeps its ID and price. The command ends once a list asked for afterwards no longer shows the leg as on. A
refused or unanswered edit is never followed by a cancel. Two cancels at the same moment can leave a pair with no leg on,
and Orderly allows one pair per side: if the list shows that, and neither leg ended or filled, the root is cancelled.
A leg that another device switches on again between that list and the cancel is cancelled with it. Legs of a BRACKET or
a sized `TP_SL` are still refused on their own.

A child listed with `is_activated: false` is no order, with or without a price; it must not make its whole root
unreadable, which would hide the leg that is on. The exception is a leg that waits for its BRACKET entry: its container
reads `false` too and it has a price (`switched_off`). A stream row comes without its container: its leg waits only if
the store has the entry. A row that says a priced leg ended or filled is always heard. Not yet checked live: no broker
has a usable test key.

SDK `cancelAllOrders`
uses both native account-wide DELETE paths for every broker, including when
the latest SDK store frame has no orders.

Native terminal stop fill references stay with the child until it settles:
the fill was delivered, a dated close confirms it, and fresh orders show no
live group leg. A position side keeps only its newest settled child, and at
most 256 children are tracked; capacity retires settled children first, then
ones that are stalled or have no closure. A retired child leaves a tombstone
(the latest 4096). Its closure stays published for 10 minutes of engine time
after it retires, whatever settles later; hosts read the store once per
coalesced batch, so a later settlement must never withdraw it. At most 256
retired closures are kept across all sides, oldest first out. A report for a tombstoned child, or for an untracked child dated no later
than the newest forgotten one (or undated), is unknown: it is never delivered
and proves no closure. Distinct native executions of one child may carry
different last quantities; only copies of the same execution must agree.

Dispatched writes answered with HTTP 429, 408, or 5xx, or native rate code
`-1003`, have an unknown outcome even if the body claims refusal. They are
never resent or followed by a protective put-back. Check Open Orders before
retrying; native diagnostics remain available separately from that message.
If the regular and algo bulk cancellations have mixed failures, the terminal
error retains the first ambiguous failure's warning and diagnostics so an
earlier definitive refusal cannot hide the unknown outcome.
The same warning covers lost transport responses and native Unknown codes;
normalization preserves the original diagnostic even across multiple failures.

The shared SDK engine transport preserves signed request bytes through direct
requests, REST proxies and the raw HTTP-over-WebSocket adapter. Intermediary
authorization may add headers but cannot change signed bytes or venue headers.
Hosts apply account socket routing to the venue's declared roles and feeds.
Custom providers requiring upgrade headers fail before startup when the host
cannot send those headers.
Disposal aborts pending requests, including deferred authorization.
Client-order lookup is unsupported; the four history/query methods use
documented native reads.

The independent legacy comparator is test-only under
`packages/safe-cex/src/__tests__/reference/orderly`. Its declared corrections
are in `sdk-rs/harness/known-ts-fixes-orderly.mjs`; no native output is passed
to those corrections.

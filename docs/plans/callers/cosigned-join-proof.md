# COSIGNED join proof

A fresh private COSIGNED connection completes the existing pending-join probe
before it attaches to an account, becomes its signer or receives account state.
The server builds native private-startup requests on the account's existing
route, or a local admission challenge for a covered public-key venue.
The joining device returns signatures through the existing `sign-req` /
`sign-res` wire; it does not provide the request or a verification result.

COSIGNED proof readiness is independent of DELEGATED hosted eligibility.
The exact proof-ready venue names are:

| Venue | Probe |
| --- | --- |
| `bybit` | Native private startup, existing Bybit session suite |
| `bybitinverse` | Native inverse private startup, HMAC valid/wrong-key/replay controls and Brazil-site session suite |
| `bybitdemo`, `bybitspot` | Native demo/spot private startup and shared HMAC/session negatives; exact origin and category checks |
| `hyrotrader` | Native challenge-site private startup and shared HMAC/session negatives; server-owned canonical REST/WS map, no Bybit fallback or testnet |
| `paper` | Native private startup on Tealstreet's own demo service and shared HMAC/session negatives; REST and private socket origins compiled in, no testnet, no saved proxy route |
| `binance` | Native private startup and shared HMAC suite |
| `binancepm`, `binanceinverse`, `binancespot` | Native PAPI/DAPI/spot private startup and shared HMAC/session negatives; exact product routes |
| `binanceoptions` | Native EAPI margin-account/position/open-order startup, HMAC key/replay and Session retirement controls; mainnet only |
| `okx` | Native private startup and shared HMAC suite |
| `okxdemo` | Native demo startup and shared HMAC/session negatives; exact origin and simulated-trading headers |
| `okxeu` | Signed config before keyed discovery, full native EEA startup, bounded signature-refusal retry and shared HMAC/session negatives |
| `okxeudemo` | Exact EEA demo startup with one simulated-trading header per private read, bounded signature-refusal retry and fresh connection proof |
| `bitget` | Native private startup and shared HMAC suite |
| `bitgetusdc` | Native USDC private startup and shared HMAC/session negatives; exact product type |
| `blofin` | Native private startup and shared HMAC suite |
| `kucoin` | Native private startup and shared HMAC suite; mainnet only |
| `asterdex` V1 only | Native HMAC private startup on mainnet/testnet, actual device batch codec and connection-bound negative controls |
| `mexc` | Native signed position-mode/account reads and private-stream HMAC; wrong-key, replay and socket/Session controls; mainnet only |
| `lighter`, `lighter-robinhood` | Local Schnorr challenge against routed venue registration for the captured account/API-key slot; wrong-key, replay, foreign-socket, retirement and registration-rotation controls |
| `coinbase`, `coinbasespot` | Native CDP JWT ES256/Ed25519 and complete DRB/Advanced Trade private startup; server claims, signature-only replies, wrong-key/replay/socket/owner controls; mainnet only |
| `paradex` | One-use Stark admission challenge for the captured account address, subkey public key, owner and network; wrong-key, replay and foreign-socket controls |
| `backpack` | Local Ed25519 challenge against the captured canonical base64 API public key; wrong-key, replay, foreign-socket and actual-WASM Session controls |

Backpack public keys must decode canonically to exactly 32 bytes; missing,
malformed or zero public keys refuse before requesting a signature. The server
derives the identity from its captured authenticated owner, venue/network and
API key, never from response facts. Its local proof does not perform unsigned
account reads or venue authentication. Ordinary engine startup still handles
venue authorization and errors after possession is established.

The native Backpack Session suite needs no browser artifacts. Its additional
real-device test is explicitly ignored in that run because it needs Node 22 and
a built Backpack module. Run it separately from `sdk-rs/` after
`bash sdk-rs/harness/build.sh --venue backpack` from the repository root:

```sh
SAFE_CEX_BACKPACK_JOIN_WASM="$PWD/hosts/wasm/pkg/node/safe_cex_wasm.js" \
  cargo test --locked -p safe-cex-exchange-server --features delegated-order-frames \
  --lib backpack_actual_wasm_production_session_join_and_negatives -j1 \
  -- --ignored --test-threads=1
```

This executes the production Session challenge through the actual WASM local
provider for correct-key, different-key, replay and foreign-socket controls.
It supplies only synthetic device keys and forbids HTTP and venue sockets.

`okxeudemo` has its own exact catalog entry and demo-header/private-startup
controls; EEA mainnet readiness alone never admits it.
EEA bootstrap retains the original config authority until catalogue completion;
config success alone cannot satisfy private readiness. A second consecutive
`50113` for a bootstrap read refuses permanently after one re-signed retry,
without extending the captured admission deadline.

Lighter registration uses the existing public `GET /api/v1/apikeys` with the
captured account index and API-key index. Its exact venue/network chooses the
existing native origin. The expected public key comes from that response, not
from init JSON or a proof reply. The [official request](https://github.com/elliottech/lighter-python/blob/main/docs/AccountApi.md#apikeys)
and [registered-key model](https://github.com/elliottech/lighter-python/blob/main/docs/ApiKey.md)
match that account/slot/public-key contract.

The pending attempt holds the existing slot queue, pacer and captured
socket/init/token/lease deadline. Its canonical proof identity includes the
registered key. An existing actor's incarnation and immutable signer binding
are captured before lookup and retained through final attachment. A retired
actor or changed registration refuses instead of rebinding a resident. Both cold
COSIGNED and DELEGATED construction recheck registration under the captured
authority; a DELEGATED provider must also match before publication.
Account sharing, venue policy/metadata, beta gates and signing modes are unchanged.

Paradex's COSIGNED proof captures the public account/subkey pair before queueing;
the public init key must be the account address. Hex spellings (prefix case,
leading zeros, digit case) name one canonical account and attach the same
resident. Malformed or mismatched facts get a typed refusal and never select a
private-startup proof. Normal venue startup still handles subkey authorization
and venue refusals. DELEGATED joins are unchanged.

The prepared Paradex WASM family links the existing device admission recipe;
this changes the WASM fingerprint and needs a measured release/pin. It does not
lift the separate live Hosted test gate. After building the Paradex family,
run the real-device Session controls from `sdk-rs/` with Node 22 on PATH:

```sh
SAFE_CEX_PARADEX_JOIN_WASM="$PWD/hosts/wasm/pkg/node/safe_cex_wasm.js" \
  cargo test --locked -j1 -p safe-cex-exchange-server --lib \
  paradex_actual_wasm_session -- --ignored --test-threads=1
```

These four explicitly selected tests execute positive mainnet/testnet challenges,
a wrong-key refusal, consumed/previous-attempt replay and foreign-socket refusal
through the real WASM provider. Their device fixture uses only synthetic scalars
and forbids venue HTTP and sockets. Default native runs ignore these cases until
the artifact is supplied; an ignored result is not a device-integration pass.

Only these exact names are admitted; the catalog never matches a family prefix.
AsterDEX additionally checks the init shape: address-prefixed keys or nonempty
main-wallet application IDs remain unavailable. Only its V1 API-key shape gets
the native `asterdex.apiVersion: "v1"` setting. The accounting ledger explicitly
excludes the V3 wallet shape; V1 readiness is not wallet possession proof.
An unsupported proof returns the existing account error envelope with
`initRefused: true`, `kind: "proof-unavailable"`, `transient: false` and
`outcome: "notSent"`. The server attaches no holder, starts no signing request or
probe, and leaves an existing resident account intact. An unknown or retired
venue still uses its existing unsupported-venue refusal.

When the page itself could not answer because the computer's clock is wrong, or because it
could not read the account's key, the server still sends its general `unverified` text. The
page knows more: `respondToJoinProof` passes a ready-to-show sentence to its optional last
argument, `onRefused`. Show that sentence in place of the `unverified` text until the account
is asked for again. `createCosignedClient` already does this.

Hosts must surface this refusal and keep the account unadmitted. They must not
interpret silence, an existing resident account or a matching settings
fingerprint as successful verification. A new proof family needs positive,
different-key, previous-attempt-signature and consumed-response coverage before
it enters the proof-ready catalog. Public-key family helpers alone do not make
a venue ready.

During verification, method, snapshot and algo requests are refused as
`verifying`, not queued. Invalid credentials return the existing non-transient
`unverified` refusal; network/rate-limit/timeout uncertainty returns its transient
variant. The candidate proof never changes the resident signer on failure.
Successful same-connection matching inits refresh the existing snapshot, and
same-user COSIGNED resumes within the existing 60-second window keep the current
resume contract. Token expiry, lease authority, output retirement and captured
connection/generation checks continue to apply.

DELEGATED retains the generic hosted eligibility rule, its handover and local
signer. KuCoin mainnet now has a configured Futures origin and qualifies under
that rule; its private-startup proof is still required. Account identity,
retention and socket protocol version are unchanged, and no refusal grants
permission to retry an interrupted write.

A pre-probe registry compatibility refusal uses the existing `msg`/`error`
envelope with `data[1].initRefused: true`, `kind: "signing-mode"` and
`transient: false`. Its message is "The requested account signing mode is
unavailable; account not attached". This class does not assert that a key was
tested or found invalid. Hosts must preserve the class, show the opaque message,
and keep that registration unadmitted; a fresh handover retry is not a remedy.
The reason stays off the socket. Existing custody-mode, identity and holder
checks still apply, and this response does not authorize replacing an account
or replaying a write.

# WEEX signing and write uncertainty

Contract V3 signs REST as `timestamp + METHOD + path/query + body` and private
WebSocket upgrades as `timestamp + /v3/ws/private`, using base64 of the raw
HMAC-SHA256 result. There is no socket login frame. A header-capable transport
is required for the private socket; browsers retain REST polling.

Local, RemoteSigner and PayloadSigner accounts use the same dispatch recipes.
The remote callback receives only the canonical payload and base64 format.
API secrets remain in the signing provider. WEEX also requires a plaintext
`ACCESS-PASSPHRASE` header: provision it through trusted setup on the executing
host. The provider keeps it behind a separate Present reference, never in the
HMAC preimage, remote callback request, or generic exchange options. Missing
passphrases refuse at construction; a MAC cannot supply that header.

PayloadSigner supports canonical HMAC payloads and keeps private feeds REST-only.
It must retain its own key material, not read it from callback `this`. RemoteSigner
takes precedence and never falls back to PayloadSigner or a local secret.
Secondary remote keys refuse with `unsupported` / `notSent` before I/O because
the raw HMAC callback cannot select a credential slot. Local and PayloadSigner
secondary reads retain the existing slot selection and passphrase fallback.
WEEX has no separate wallet/agent cosignature in this authentication scheme;
delegation uses a provisioned API key and canonical payload callback.

The construction declaration enables hosted signing and payload signing; the
SDK beta roster and generated WASM loader include WEEX. Native fixture providers
compare every signed REST request and socket upgrade with a hosted capture,
including secondary reads and uncertain write outcomes.

## Write uncertainty

The engine seals dispatched HTTP 429, 408 and 5xx writes as unknown before
native authentication/refusal codes can override the outcome. Native code
`429` inside HTTP 200 is also unknown, in both envelopes and per-order rows.
These rate failures direct the caller to Check Open Orders while retaining
native diagnostics; they never authorize a resend or protective put-back.
Reads and documented refusals on non-ambiguous statuses keep their existing
classification.

# Polymarket signing

## Rowless named cancellation

`CancelOrdersWithSymbols` requires a stored row unless `own_orders` is set by
an algo naming its own lost order (TEAL-25). A missing row without that flag
refuses the whole batch NotSent before starting a trading job. The native
request still cancels by id alone and sends no market; `not_canceled` remains
a failed command rather than a successful cancellation.

## Signing

The connector uses CLOB V2 on Polygon (chain 137): EIP-712 wallet signatures
for L1 credential derivation and orders, and URL-safe base64 HMAC-SHA256 over
`seconds + method + path + exact body` for L2 REST authentication. Query strings
are excluded from the L2 preimage. Deposit wallets (signature type 3) use the
ERC-7739 nested order signature; proxy and Safe accounts retain types 1 and 2.

Hosted `RemoteSigner` and delegated `PayloadSigner` remain explicitly disabled
in `construction-rules.json`. The private user WebSocket authenticates with
`{apiKey, secret, passphrase}`: it requires the actual L2 API secret, not a
signature. A signature-only callback cannot construct this subscription while
keeping secret material on the device. Wallet signing and L2 HMAC also use
different key types; enabling just one would not provide private-account
parity. SDK and native construction refuse these modes with `unsupported` /
`notSent` before credentials are decoded, callbacks run or transport starts.
Hosted construction also enforces SDK beta admission: Polymarket stays OUT
for both public and private accounts there. Client construction remains
available behind the SDK beta layer; private delegated custody still refuses.
Independent venue codecs and their signing vectors remain tested.

The existing local connector supports its wallet/proxy/Safe/deposit-wallet
account types. Those account forms do not substitute for the user-channel
credential. The beta venue admission list is unchanged. Supporting hosted
accounts requires a separately designed credential/session transport (or a
venue-supported signature-based user stream), not exporting the API secret in
a signer payload or result.

Protocol references:
- [Authentication](https://docs.polymarket.com/getting-started/api)
- [User stream](https://docs.polymarket.com/trading/realtime-order-updates)
- [CLOB client V2](https://github.com/Polymarket/clob-client-v2)

The local signing module retains independent official-client golden vectors
for L1, L2 and all four order signature types. No remote signing vector or WS
signature is claimed for a mode that cannot authenticate this protocol.

Order sizing follows the legacy TS connector at
`packages/safe-cex/src/__tests__/reference/polymarket/polymarket.exchange.ts:660`:
`precision.amount` counts decimal digits for `Number(amount.toFixed(...))`,
followed by the official builder's share rounding. Each input produces one
payload, including sizes above the market maximum; the venue supplies any
refusal. Minimum-size and supported-order checks remain before dispatch.
KNOWN-ISSUE: TS sends above-max; venue refuses. Decimal rounding can also
under-allocate; the exact TS result is retained for exact parity per Sam's decision.

Unknown write outcomes retain the native diagnostic and use `We couldn’t confirm this change. Check your open orders before trying again.`.
The passive indexed journal preserves accepted orders, the uncertain element and
unsent suffix; the existing driver stops without retrying. A single attributed
`CommandError` and `order.outcome_unknown` event accompany the terminal, without
logging signed bodies or credentials. Definite native refusals remain refusals.

The immutable one-times leverage read also writes native SETTINGS rails for the
requested symbol. Server and LOCAL SCXF consumers observe that confirmed result
through FrameStore; no TypeScript cache mutation or private request is required.

## Limit amends

The CLOB has no order modify or replace endpoint, so an amend cancels the
order, proves the cancel and its final fills, then places the unfilled rest
(TEAL-243). A replacement refused after the cancel loses the order, so before
the cancel the amend refuses `NotSent`, with "Your … order was not changed",
any replacement the venue would refuse by a rule it publishes:

- price outside tick to 1 − tick, an unsupported tick size, or an inactive
  market (`prepare`, as for any placement);
- unfilled shares (the amended total less every known fill) below the
  market's `orderMinSize`;
- a balance short of what the replacement needs. Open orders reserve
  `balance − Σ(openOrderSize − filledAmount)` ([order lifecycle](https://docs.polymarket.com/concepts/order-lifecycle)):
  collateral for buys, the token's shares for sells. Only a replacement
  holding more than the cancel frees reads `GET /balance-allowance` (COLLATERAL
  for a buy, CONDITIONAL with the `token_id` for a sell). It is compared against
  that balance less the other open orders on the same asset. A failed or
  unreadable read also refuses `NotSent`: "Polymarket's balance couldn't be read. Try again."

Not checked: allowances (the original order already cleared the same spender)
and fees, which Polymarket does not publish as a reservation. Fills after the
check can still leave too little to re-place, and a balance that moves
between the read and the replacement can still refuse it. Both end "was
cancelled and its replacement was declined", never Unknown, and nothing is
resent.

Legacy TS (`updateOrder`) cancels first with none of these checks. Rust
deviates only to avoid the loss.

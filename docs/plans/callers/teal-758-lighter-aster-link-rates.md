# A builder rate per trader on Lighter and AsterDEX (TEAL-758)

Until now both venues charged one fixed builder fee. A host can now name each trader's own
rate, in basis points: 0 to 10 in steps of 0.01.

| The host                                    | Orders carry                                                              |
| ------------------------------------------- | ------------------------------------------------------------------------- |
| never names a rate                          | The standard fee: Lighter 2.5 bps for takers and 0 for makers, Aster 1 bp |
| names `null` (not read yet, or read failed) | No builder fields, no approval needed                                     |
| names `0`                                   | No builder fields, no approval needed                                     |
| names a rate                                | That rate: Lighter takers only, Aster on every order                      |

- **Call `exchange.setBuilderFeeBps(bps | null)`** on the page's exchange, before `start()` and
  again whenever the rate is read. It needs no rebuild. An order already being prepared keeps the
  rate it started with. A mirror sends it on as `ui:state { builderFeeBps }`, and the worker keeps
  it for a recovered engine. Other venues ignore it.
- **Call it again once the worker is registered.** A mirror's earlier message reaches no worker,
  which would run LOCAL algos at the standard fee until the next call.
- **A `null` never clears a known rate**, so a failed re-read is safe to report.
- **Name `null` rather than nothing** while a signed-in trader's rate is unknown. Naming nothing
  charges the standard fee, which may be more than they agreed to.
- **Hosted accounts**: put `builderFeeBps` in the `init` payload (`buildHostedInitPayload` carries
  it) and send `{op: "set-builder-fee", accountName, data: {builderFeeBps}}` on each change. It is
  not part of the account's identity, so it never rebuilds a resident. Flowstack accounts and
  public accounts carry none.
- **Never charge above the approval.** `chargeableBuilderFeeBps(protocol, assigned, approved)`
  takes basis points (a Lighter cap of 300 is 3) and gives the rate to name: a raised rate waits at the approved cap until the trader approves it.
- **Approvals**: Lighter takes `lighterApprovalFeeCaps(bps)`. Aster takes
  `asterBuilderFeeRate(bps)`; a wallet that approved this builder before must pass
  `alreadyApproved: true`, because Aster changes a cap through `updateBuilder`.

Order: this change, then the wasm pin and the hosted server roll, then the caller. An older wasm
rejects the command, and an older server ignores the field and the op and keeps the standard fee.

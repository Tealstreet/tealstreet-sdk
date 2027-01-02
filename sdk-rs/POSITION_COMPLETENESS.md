# Position completeness (TEAL-294)

`Store::positions_complete()` / `loaded.positionsComplete` means the account's
position population reconciled cleanly. `loaded.positions` still means a table
arrived. An empty loaded table alone does not prove that an account is flat.

The engine signal starts false. The initial Store DTO and FrameStore omit the
optional field when proof is absent; absence still means incomplete and preserves
legacy loaded-category objects for existing callers. `set_positions`, account reset, rejected position
evidence and failed fresh reads clear it. `upsert_position` and
`update_positions` cannot establish it. A venue calls `reconcile_positions`
only after its complete census has committed, with no rejected, unlisted or
held population. Multi-product venues must prove every required scope.
Public-only/no-credential placeholder tables do not certify a private account.
Some incremental feeds conservatively clear the signal until the next census.
Recognizable malformed/missing position envelopes also revoke proof. Their
population barrier fences censuses issued before the rejected observation,
including when no position identity has ever been admitted. Held censuses cannot
restore proof. Known unlisted symbols reject only their own scope, so they do
not retain unrelated positions that a clean census proves closed.

A list missing only positions on markets the SDK doesn't list stays incomplete, and names those
symbols (`Store::positions_complete_except`, `positionsCompleteExcept`, TEAL-1258), so a missing
row still proves any other listed symbol flat. The rules are in `README.md`; the audit below says
where each family rejects a row, and the name goes with it when its market lookup found nothing.

Zero contracts **and** zero notional close a row. A zero-contract row carrying
notional, including an unknown/non-finite notional, remains visible and prevents
completeness. Explicit closure code must clear both values. Completeness says
nothing about price/PnL freshness, whether the private stream dropped since the census
(`loaded.positionsStale`, see `README.md`) or whether a read was issued after a write;
`readPositions` retains its separate generation and settle-time requirements.

STATUS loaded bit 5 carries the proof through native snapshots, frame-fed
engines, WASM and FrameStore. Old sources without that bit are incomplete.
FrameStore and frame-fed engines also require successfully decoded positions,
so STATUS alone cannot establish proof. Malformed frames or rejected catalogues
revoke proof and require a new decoded position table before STATUS can restore it.
Risk projections clear when proof is revoked,
including on a STATUS-only update. Fresh position reads cannot answer an empty
unqualified success from incomplete state; explicit `skipped` answers still
name the unrepresented exposure. Native/browser close-all and all-symbol
leverage paths require proof before interpreting missing rows as flat.

A positions table and the STATUS that governs it commit together. The source
writes STATUS beside every POSITIONS section, and every split route keeps them
in one message: the native size segmenter, and the hosted readiness-barrier,
selected-ticker and financial-reference publications. Receivers (frame-fed
engines and FrameStore) revoke proof when a POSITIONS section arrives without
STATUS, so a future split can only withhold proof until its STATUS, never show a
replacement table under the previous population's proof.

Polymarket's catalogue loads only open markets. A `redeemable` holding sits on a
resolved market, so it is a settled claim and does not withhold proof; a holding
on a closed but unresolved, uncatalogued market still does.

A private spot-only account (Binance, Bybit, Coinbase portfolio, Hyperliquid,
Kraken, KuCoin and BingX spot) holds no derivative positions, so its empty table
is reconciled complete. A snapshot frame proves completeness only when it also
carries a decoded POSITIONS section. A FrameStore sequence gap revokes published
proof until a recovery snapshot. Bitget treats a census cut before a later
position message like a held one: it neither proves absence nor answers a fresh
read, and the next read does. Bitrue's `ACCOUNT_UPDATE` names no position, so every
one marks the list out of date until the account is read again, about 350 ms after
the last. A position message a venue cannot decode does the same (TEAL-1296).
Failed position reads on Coinbase, KuCoin, WOO,
TxFlow and Bitrue revoke proof as the engine's fresh-read failures do.

PR #4046's Live Activity reader is a separate open change at the time of this
audit. Its reviewed fallback returns only `open` or `unavailable`; restoring
`flat` must require this signal in the same engine read as the position rows.

## Venue mapper audit

All 26 Rust venue families were inspected, including their variants and shared
REST/stream mappers. The paths below previously had no engine completeness
invalidation, even where they retained a previously known row. Rejection of a
first-ever row has no previous row to retain. Derive was added later (TEAL-1200).

| Family      | Rejection/drop paths covered                                                                                                                | Clean reconciliation boundary                                                                                 |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| ApeX Omni   | Position JSON/identity, unknown market, invalid size/side; retained rows and newer-row holds                                                | Complete account snapshot or unheld positions read with no rejected rows                                      |
| AsterDEX    | PositionRisk JSON, unreadable quantity/economics, unidentified legs, zero quantity with nonzero/unreadable notional                         | Current full positions read, rejection-free                                                                   |
| Backpack    | REST position decode, missing/malformed catalogue, unlisted exposure; positionUpdate decode/unknown symbol                                  | Current full positions read, no rejected/held/unlisted rows                                                   |
| Binance     | PositionRisk JSON/quantity and discovery/unlisted market; ACCOUNT_UPDATE; Options full-list decode, duplicates/unknown symbols/side/numbers | Joined current PositionRisk/settings read without rejects/unlisted rows; atomic Options list                  |
| BingX       | REST row decode/identity, unavailable/unlisted markets; ACCOUNT_UPDATE partial/malformed positions                                          | Current full positions read without skipped/unlisted rows                                                     |
| Bitget      | Classic/UTA map errors, unreadable supplied quantity aliases or zero available with locked exposure; position envelope/row rejection        | Unheld current full positions read, no skips/mode conflicts or newer population observation                   |
| Bitrue      | Account coin/group decode, malformed/missing contract, invalid position fields and unlisted contracts                                       | Admitted account snapshot without rejected/unlisted positions                                                 |
| Bitunix     | Position row/identity/native value rejection, partial snapshot/mode disagreement; missing or malformed position notification                | Complete admitted position axis with no rejected rows                                                         |
| BloFin      | Missing/unreadable authoritative size, instrument/market filtering; streamed malformed or unmapped positions                                | Positions plus balance census, no rejected/unlisted rows; streams do not grant proof                          |
| Bybit       | Unreadable size/identity/numbers, malformed frames, Greeks/inactive row filtering, uncatalogued exposure; Hyro atomic snapshot rejection    | Every enabled category and settle-coin join clean and unheld, including degraded Options; Hyro clean snapshot |
| Coinbase    | INTX/CFM position mapping/identity and partial snapshots; DRB array/row/duplicate/market/overlay validation and changes notifications       | Current complete positions response; DRB validated full population plus bounded post-issue overlay            |
| Crypto.com  | REST decode/strict quantity and native cost/identity/market; user.positions nested envelopes, rows and closure filters                      | Full positions read without rejected/unlisted or held rows                                                    |
| Derive      | Unreadable or `failed_to_fetch` subaccount, unported instrument, unlisted market, zero size with nonzero mark value; trades/balances frames | `get_subaccount` sent after the last known change, every row shown or a plain zero                            |
| GRVT        | REST position decode/instrument/numeric mapping; v1.position decode and stale-read fallback                                                 | Current full positions census with no rejected records                                                        |
| Hyperliquid | AssetPosition decode/unknown coin/excluded exposure, size/value mismatch; dex and fill-derived partial populations                          | Core and every discovered dex have a clean authoritative/full population                                      |
| Kraken      | REST/WS position decode/identity/market/economics, partial open_positions arrays                                                            | Current clean REST census or complete clean WS snapshot, with no unlisted exposure                            |
| KuCoin      | Futures position decode/identity, unavailable/unlisted contract, retained newer rows                                                        | Full futures positions read with no unidentified/skipped symbols                                              |
| Lighter     | PositionWire decode/market lookup/invalid limits, unconfirmed size, rejected or held snapshot rows                                          | Account snapshot with clean coverage, explicit positions and no newer-frame hold                              |
| MEXC        | REST PositionRow decode/identity and unlisted/failed market; push.personal.position decode/map and newer revision                           | Complete current positions read with no rejected rows                                                         |
| OKX         | PositionRow decode/scope/identity, missing mark or market, unlisted instruments; streamed partial positions                                 | Joined account population, no rejected/unlisted rows or newer-row holds                                       |
| Orderly     | Position decode/mode/market/quantity and unknown identity; malformed streamed position records                                              | Current complete account positions population with clean coverage                                             |
| Paradex     | Market registration, PositionRow/map failure, unknown/unlisted market, stale/held rows; partial position messages                           | Current unheld full positions read with clean coverage and no unlisted rows                                   |
| Phemex      | Position decode, settlement mismatch, missing market/context/map; positions_p decode/map and partial slices                                 | Both USDT and USDC slices reconciled cleanly                                                                  |
| Polymarket  | Holding decode/asset identity/duplicate/catalogue mapping; partial/pagination bounds and stale snapshot                                     | Current complete holdings census with no rejected rows                                                        |
| TxFlow      | AssetPosition decode/asset/mode/leverage and unlisted/unknown ownership                                                                     | Complete state population with no rejected rows                                                               |
| WEEX        | PositionRow/staging decode, identity and metadata lookup; positions notifications                                                           | Current staged full population with no skipped rows or failed account census                                  |
| WOO         | REST position decode/quantity/market/valuation, unknown sides and retained identities; fill-derived estimates                               | Current full positions read with no anonymous or named skips                                                  |

Backpack, Binance futures/Options, Bitrue, Bitunix, Bybit, Crypto.com, GRVT,
Hyperliquid, Lighter, TxFlow and WEEX carry independent native notional evidence beside
size; zero-size rows carrying it are retained (AsterDEX withholds
proof for its dropped inconsistent row). Other post-map zero-size filters now
retain nonzero notional. Venue formulas that derive notional from a validated
zero quantity still produce an ordinary zero-exposure closure.

The outer-envelope audit also covers missing/null payloads before typed row
mapping on ApeX, Backpack, Crypto.com, GRVT, KuCoin, Lighter, OKX, Orderly,
Paradex, Phemex, TxFlow and WEEX, and unreadable AsterDEX account updates.
Paradex template 22 revokes proof before even the binary frame/body decoder can
fail. Phemex captures a separate account population observation for both settlement
slices, preserving unrelated valid rows while withholding stale proof. ApeX and
KuCoin require the REST census's account revision to remain current, so an unnamed first rejected stream row also fences an older census.

The regression tests first fail on both Bybit cases and MEXC's rejected first
position. Additional controls cover a clean census restoring proof, a rejected
stream revoking it, STATUS propagation/readiness clamping, explicit closure and
STATUS-only risk invalidation. Held-census regressions cover rejected/missing
notifications on Binance, Bitget, Bitunix, Hyperliquid, Kraken and OKX; MEXC and
BingX also cover malformed-envelope revocation. Kraken tests both REST and WS
unlisted exposure; Backpack also covers a malformed unlisted first row. Bybit
keeps proof false while an enabled Options catalogue is degraded.

Authoritative numeric decoding is separate from tolerant valuation fields:
BloFin requires explicit finite size; Crypto.com requires finite quantity and
native cost; Bitget rejects unreadable supplied quantity aliases and cannot infer
zero from available contracts while locked exposure remains; Bitunix rejects
unreadable supplied native position value. Explicit readable zero remains a
closure control in the regressions.

The final guard regressions include ApeX malformed account population, AsterDEX
unreadable account updates, Backpack/Crypto.com missing position payloads, GRVT
missing feed with an older census, Lighter unreadable nested data, Orderly/WEEX
missing data, Paradex missing JSON and truncated binary template 22, Phemex
rejected first rows fencing both older slices, and TxFlow malformed state.
BloFin/Crypto.com/Bitget numeric failures were observed before the strict mapping
fixes, alongside the original red-first Bybit/MEXC and later Bitunix regressions.

The follow-up rejection audit also covers BingX zero-size residual PnL (including
unlisted markets), Binance linear zero-size rows without native notional, GRVT
REST zero-size rows without native value, and scalar/null members of Lighter's
position maps. GRVT's compact zero-size stream closure remains valid but cannot
grant census proof. Bybit Inactive-only notifications fence older censuses, and
foreign zero-size rows require explicit zero value before they can be omitted.
Each of these paths has a regression and clean census controls; the concrete
venue failures and malformed-frame proof leaks were observed before their fixes.

Proof that was taken away has to come back without a reconnect, since hosts end a
closed trade on a complete list (TEAL-1258). Nothing polls positions on OKX and GRVT,
so they ask again themselves. An OKX push whose every row can be stored keeps the
proof the list had, even during a read. Any other push, or a positions push that
overtakes the read of an unproven list, has it read again 0.5 s later. BloFin polls
every 10 s, keeps the proof through a push that repeats every position the list holds
or names as missing, and reads again at once after one that doesn't (TEAL-1252). GRVT
reads again 0.5 s after any position message and 5 s after a read that failed. A list
that is incomplete only because of a row in a market the engine does not list is not
read again until the next push.

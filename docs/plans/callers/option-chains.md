# Option chains and full option terms (TEAL-422)

Design: NX `docs/plans/OPTIONS_ABSTRACTION_v1.md` §4.1, §4.2 and invariant 2.

**`Market.option` gains `chain`, `index` and `settlementPrice`.** `chain` is a
venue-scoped ID for every expiry and strike sharing underlying, index and
settlement; it is how one underlying carries more than one chain. `index` is the
price index the option settles against. `settlementPrice` is `null` until the
venue publishes it. Bybit and Binance list live options only, so it is `null` there.

| Venue   | `chain`                               | `index`                       |
| ------- | ------------------------------------- | ----------------------------- |
| Bybit   | base + settle coin (`BTCUSDT`)        | base + quote coin (`BTCUSDT`) |
| Binance | the contract's underlying (`BTCUSDT`) | the same underlying           |

Bybit names neither, so both follow its display-name family (`BTCUSDT-6NOV26-…`).

**Every option market reports `isInverse: false`.** A coin-settled option is a fixed
size of the underlying, not a fixed-value contract. The frame decoder sets it from the
product kind, so it holds even when an option's terms are incomplete.

**`fetchOptionChains()` replaces `fetchOptionExpiries(underlying)` (direct cutover).**
It answers from the catalogue with no I/O: one `OptionChainSummary`
(`chain`, `underlying`, `index`, `premiumAsset`, `settleAsset`, ascending `expiries`)
per chain, ordered by underlying then chain. The capability key is `optionChains`.
The engine command is `fetchOptionChains`; `fetchOptionExpiries` no longer decodes.

**`OptionChainQuery.chain`** names one chain. A query that names none takes its
underlying's sole listed chain at admission, so a chain listed while the read is in
flight cannot widen the answer. It is refused `invalidInput`/`notSent` before any
request when the underlying lists more than one chain, or none yet (including before
the catalogue loads).

**Frame:** `DERIVATIVE_PRODUCTS` (section 17) appends f64 `settlementPrice[n]` and
string refs `(chain, index)[n]`. Older readers ignore them. A frame from an older
producer has no chain columns, so its options carry no `option` terms rather than
guessed ones.

**Callers:** NX `apps/web/src/utils/exchange/delegatedExchange.ts` (proxy list and
capability projection) and `apps/web/src/utils/telemetry/transientReadReport.ts` (the
mirror of `TRANSIENT_READ_OPS`) move in the NX companion, with the regenerated Monaco
types and the tests that name the capability keys.

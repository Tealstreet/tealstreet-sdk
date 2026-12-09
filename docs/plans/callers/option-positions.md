# Option positions: value, margin and settlement (TEAL-430)

Design: NX `docs/plans/OPTIONS_ABSTRACTION_v1.md` §7 and invariants 3 to 5.

**What each `Position` field means on an option.** Every field that can be unknown is
`null` (or absent) when it is, never 0.

| Field              | On an option                                                                                                              |
| ------------------ | ------------------------------------------------------------------------------------------------------------------------- |
| `contracts`        | Underlying units, as on every market; `extra.contractsNative` holds native contracts                                      |
| `entryPrice`       | Average premium, in the premium asset                                                                                     |
| `unrealizedPnl`    | Quote-valued (USD), as on every market                                                                                    |
| `notional`         | Current premium value in quote: `abs(contracts) × mark`. `null` when the mark is unknown. Not exposure: exposure is delta |
| `leverage`         | 1                                                                                                                         |
| `liquidationPrice` | The venue's value where published, else `null`                                                                            |
| `marginSize`       | Initial margin where published                                                                                            |

**`Position.option`** is present on every open option position:

| Field               | Type                         | Notes                                                                       |
| ------------------- | ---------------------------- | --------------------------------------------------------------------------- |
| `greeks`            | `OptionGreeks`, optional     | Position totals, signed by side, with a convention; absent if unpublished   |
| `markIv`            | `number \| null`             | A fraction                                                                  |
| `maintenanceMargin` | `number \| null`             | Quote currency. A published 0 (a long option) is a real zero                |
| `settlement`        | `OptionSettlement`, optional | Absent while live; `{ status: 'pending' \| 'settled', price }` after expiry |

`settlement` is `pending` from the listed expiry until the venue removes the position, and
`settled` once the market's `option.settlementPrice` is published. It is computed when the
position row is mapped, so it moves on the next position update after expiry.

**Venues, as mapped 2026-12-09:**

| Field               | Bybit (`/v5/position/list`, `position` topic)               | Binance (`/eapi/v1/position`)                                                                               |
| ------------------- | ----------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `notional`          | `abs(size) × markPrice`; no positive `markPrice` is unknown | `abs(markValue)` (docs: `markPrice` × quantity); no positive mark is unknown                                |
| `greeks`            | The row's totals, `unmeasured`                              | `/eapi/v1/mark` per-unit greeks (`bsQuote`) × signed quantity × the listing's `unit`; none without a `unit` |
| `markIv`            | `null`: the row publishes none                              | `/eapi/v1/mark` `markIV`                                                                                    |
| `maintenanceMargin` | `positionMM`                                                | `null`: the row publishes none                                                                              |
| `liquidationPrice`  | `liqPrice` where published (options send `""`)              | `null`                                                                                                      |

**Account greeks** already carry `convention` (TEAL-424): Bybit and Binance account greeks
are `unmeasured`. Deriving totals from positions where a venue publishes none belongs to
`@tealstreet/options-core`, and sums only one shared, measured convention.

**Native store.** `Store::position_options` keys a `PositionOption` row by exact position
ID. The store keeps every `Position.notional` finite, so an option valued at no known mark
keeps a placeholder there and its row's `mark` is `None`; the frame then writes the notional
as NaN, which `readPositionFrame` reads as `null`.

**Frame:** `POSITION_GREEKS` (section 18) keeps its layout and appends, after the
convention codes and padding, f64 `markIv[n]`, `maintenanceMargin[n]` and
`settlementPrice[n]` (NaN is unknown) and a u32 flags word per row: bit 0 is "greeks
published", bits 1-2 the settlement (`0` live, `1` pending, `2` settled). A row without
greeks writes NaN greeks and empty units. An older reader ignores the tail; a frame from an
older producer reads unknown, live and with greeks. `wire.mjs` exports the status table as
`SETTLEMENT_STATUSES`.

**Callers:** Core API 2.1.0 adds the fields to script typings. NX moves its regenerated
Monaco types in the companion PR.

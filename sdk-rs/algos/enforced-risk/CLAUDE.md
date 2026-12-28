# Enforced risk crate

Read [`README.md`](README.md) for the module map and the parity suites.

**Two copies of the planned-stop rules are temporary** (TEAL-465, TEAL-657). `src/host/planned_stops.rs` is a port of
the web's `enforcedRiskPlannedStops.ts` and `holdStopAsPlanned`, and web still runs the TypeScript. The end point: when
the web gate moves to this crate with the rest of its rules (PR #4421's plan), that change deletes the TypeScript and
the `web.plannedStops` parity family. Until then change both, and keep the family passing. Do not ship this module to
web as a wasm of its own: until that file loads, openings within max loss would be refused.

What each list proves about a planned stop (`PlannedStopObservation::of_lists`): only the held-stop warning waits for a
current **order** list; a latch and a planned stop never do, or a side could stay closed without limit (TEAL-1049). An
out-of-date **positions** list ends no planned stop, latch or warning, and holds no stop; only cover of the position it
shows releases a latch (TEAL-1099).

`of_lists` takes the order list as read only from `StoreView::orders_list_read` (`loaded.orders === true`). Do not use
`orders_loaded` for it: the JS host sets that while the answer is not known, the server host by its venue's coverage.

The web's gate filters before these rules, and a host must keep doing it, for the crate cannot see any of it:

- An account the mode does not enforce is skipped, and its stops are sent; when the mode stops covering one, call
  `forget_account`.
- A symbol with no known market, a spot market and an option are skipped; a stop on a spot market or an option is sent.
- `sending` leaves out `closeOnly` sends and `resting:` rows; `held_sends` is every send in the ledger.
- `may_be_opening` is a latched side, a send counted as `sending` does, or a journal of the symbol with no baseline or
  with fills (`baseline === null || fills.length > 0`).
- A price that is not a positive number is refused, never held (`RefusePrice`, `HeldPriceRefused`).

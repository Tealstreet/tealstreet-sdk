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

---
title: TWAP
---

Split one big order into N slices spread over a window so you don't move the
book and don't telegraph your size. The CLI's TWAP supports two slice
strategies: **market slices** (the default — each slice fires as a market
order at its scheduled time) or **chaser slices** (each slice runs a chaser
with a timeout/fail policy). List runs with `twap list`, stop with
`twap stop <id>`.

## Minimum viable

```text
twap buy $1000 into 10 over 60
```

Ten market slices of $100 each, spaced evenly across 60 minutes.

## Variations

```text
twap sell $500 into 5 over 30 reduce
```

Plain TWAP, reduce-only. Every slice is placed reduce-only, so the TWAP
winds a position down without overshooting into the other side. `reduce`
also skips the fatfinger check.

```text
twap buy $1000 into 10 over 60 chaser
```

Same shape as the minimum viable, but each slice fires as a chaser instead
of a market order. With no explicit `timeout` / `fail`, defaults apply.

```text
twap chase buy $1000 into 10 over 60
```

Same as the `chaser` form above — the `twap chase` head is the explicit
chaser-per-slice entry point. Defaults: `timeout 50% market`, `fail market`.

```text
twap chase sell $1k into 10 over 60 timeout 30% next fail next
```

Custom policy. If a slice's chaser hasn't filled by 30% of its slice
window, **move on to the next slice** instead of going market. If the
chaser errors out, also skip to the next slice. Result: a more patient
TWAP that accepts under-fill rather than crossing.

```text
twap buy $1000 duration=1h slices=10
```

Legacy `key=value` form, still parsed. Equivalent to
`twap buy $1000 into 10 over 60`. Prefer the positional form in new code.

```text
twap list
twap stop <id-prefix>
twap stop all
```

Management. `<id-prefix>` is any unique leading substring of the run id.
If it matches more than one task, nothing is stopped and the matches are listed.

## Gotchas

- **A TWAP whose slices are too small doesn't start.** Each slice must meet the
  market's amount step, minimum amount and minimum order value (often about $5).
  The error says how many slices your size can fund: use that many or fewer, or
  a larger size. `reduce` is not held to the minimum order value, except on
  Hyperliquid, which refuses any partial reduce under $10.
- **A reduce slice larger than what's left of the position never opens the
  other side**, but the venue may refuse it outright. Bitunix rejects it as
  an insufficient amount, so that slice fails and the remainder stays open.
  Size a reduce TWAP to the position, and `close` whatever is left.
- `timeout <pct> <action>` — pct is `(0, 100]`, action is `market` or
  `next`. `market` crosses at slice timeout; `next` skips the slice and
  carries its size into the schedule.
- `fail <action>` — same `{market, next}`. Fires when the chaser errors
  out (rejected, exchange returned non-ok, etc.), not when it just hasn't
  filled.
- On Phemex, a chaser waits for confirmation that the previous order ended
  and for its cumulative fills before repricing or sending a market remainder.
  If either is still unknown, the CLI reports it and skips the remainder.
  The TWAP stays listed as running until its last slice has settled, and
  `twap stop` or `kill` in that time prevents the market remainder.
- `twap chase` consumes a chaser slot per slice. If your venue rate-limits
  cancel-replace, a 60-slice TWAP can burn the budget fast.
- The CLI doesn't randomize slice timing — it fires on a uniform grid. If
  you want jitter, layer `swarm` slices on top, or pipe through `repeat`.
- Stopping a TWAP doesn't cancel orders the active slice already placed.
  Run `cancel buys` / `cancel sells` after if you want a clean book.
- The legacy `duration=1h slices=10` form accepts `1h`, `30m`, `90s` — but
  not mixed (`1h30m` doesn't parse). Stick to one unit.

## Related

- [`twap`](../reference/commands.md#twap) — full grammar + management
- [Recipe: Chaser](./chaser.md) — the per-slice chaser semantics
- [Recipe: Scale ladder](./scale-ladder.md) — limit-ladder alternative
- [`tasks` / `kill`](../reference/commands.md#kill) — task control
- [Safety → fatfinger](../reference/safety.md#fatfinger) — per-order caps

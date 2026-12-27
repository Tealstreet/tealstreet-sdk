import type { ExchangeName } from '@tealstreet/safe-cex/src/types';

/**
 * Per-venue facts the enforced-risk hosts need for planned stops (TEAL-465), kept here so web, mobile and the CLI
 * read one answer. Both are measured on mainnet, never inferred from a builder: evidence lives in
 * `docs/plans/callers/teal-478-attached-stop-scope.md`. Anything not listed, an unknown venue included, reads false,
 * which keeps the gate's fail-closed refusals (`restingNeedsStop`) and holds a stop placed while flat as planned.
 */

type RestingKinds = { readonly limit: boolean; readonly trigger: boolean };

/**
 * Venue and resting kind where the stop the gate names rides the entry: atomic with it and scoped to it, measured live
 * on single entries (TEAL-478). Only Hyperliquid was also run through a partial fill and a flatten. No trigger kind is
 * listed: no venue was measured with a stop on a stop entry.
 */
const ATTACHED_STOP_ON_RESTING: Readonly<Partial<Record<ExchangeName, RestingKinds>>> = {
  // 2026-12-09: DOGE 260@0.043846 + 240@0.045721 (`normalTpsl`) left two Stop Market children, `isPositionTpsl`
  // false. 2026-12-11: MEGA partly filled, the position closed reduce-only, and the entry's child stayed live
  // and linked to the resting remainder.
  hyperliquid: { limit: true, trigger: false },
  // 2026-12-09: DOGEUSDT 120@0.0438 + 130@0.0457 left two TP/SL rows, slQty 120 and 130.
  bitunix: { limit: true, trigger: false },
  // 2026-12-09: DOGE-USDT 0.2@0.04381 + 0.1@0.04573 left two tpsl orders. Split lots each carry the legs.
  blofin: { limit: true, trigger: false },
  // 2026-12-09: DOGEUSDTM 2@0.04374 + 1@0.04566 left two stop orders.
  kucoin: { limit: true, trigger: false },
  // 2026-12-09: DOGE_USDC 20@0.04358 + 10@0.04553 left two stops, `profitLossVolType` SEPARATE.
  mexc: { limit: true, trigger: false },
  // 2026-12-09 (limit entries, OTO): DOGE 250@0.043501 + 250@0.045479 left two stop children. A limit with legs
  // is never split (the SDK refuses it). Lighter market entries are split brackets, but a market never rests.
  lighter: { limit: true, trigger: false },
  // 2026-12-09, with SDK #4178 (`tpslMode: Partial`): DOGEUSDT 150@0.044 + 150@0.046 left two `PartialStopLoss`,
  // 150 each; BTCUSD 5+5 alike. Every engine that sends Bybit orders carries #4178 since 2026-12-13.
  bybit: { limit: true, trigger: false },
  bybitinverse: { limit: true, trigger: false },
  // Not listed: phemex, hyrotrader, woo, orderly (position-scoped); backpack limits and the split-bracket venues
  // (not atomic); bitget (classic accounts untested); apexomni (the SDK's open-orders read misses its attached
  // stops); bybitdemo, lighter-robinhood and every venue with no live test.
};

/** Whether the host may send the gate's named stop attached to a resting opening order (the book's `attachedStopOnResting`). */
export const attachesStopOnResting = (exchangeName: string, conditional: boolean): boolean => {
  const kinds = Object.hasOwn(ATTACHED_STOP_ON_RESTING, exchangeName)
    ? ATTACHED_STOP_ON_RESTING[exchangeName as ExchangeName]
    : undefined;
  return kinds !== undefined && (conditional ? kinds.trigger : kinds.limit);
};

/**
 * `attachedStop`: the venue or its engine refuses to move a stop attached to a resting entry. `attachedStopUnread`: it
 * would take the change, but the engine's rows give auto stop loss nothing to move.
 */
export type AttachedStopHeld = 'attachedStop' | 'attachedStopUnread';

/**
 * Venues where auto stop loss cannot move the stop attached to its own resting entry (TEAL-1004, read from
 * `sdk-rs/venues` 2026-12-23). An add that needs one moved must be refused before it is sent: the stop follows the order
 * (TEAL-1049), so here it would stay behind. A venue added above belongs here until its rows are proven to move.
 */
const ATTACHED_STOP_HELD: Readonly<Partial<Record<ExchangeName, AttachedStopHeld>>> = {
  // a stop is moved by placing a new one and cancelling the old, which cannot stay attached
  hyperliquid: 'attachedStop',
  bitrue: 'attachedStop',
  // its engine refuses every stop amend (TEAL-1074)
  coinbase: 'attachedStop',
  // its engine refuses an edit of a grouped stop before sending it
  lighter: 'attachedStop',
  // the stop is a field of the entry's row, with no stop row beside it
  mexc: 'attachedStopUnread',
  // the stop's row names neither its entry nor an owner
  bitunix: 'attachedStopUnread',
  // moved in place only while nothing has filled the entry: `movesUnfilledEntryStop` says where an add is let through
  blofin: 'attachedStopUnread',
  // its futures have no order edit: the engine cancels the entry and places it again
  kucoin: 'attachedStopUnread',
};

/** Why auto stop loss cannot move a resting entry's attached stop on this venue; undefined where it can. */
export const attachedStopHeldBy = (exchangeName: string | undefined): AttachedStopHeld | undefined =>
  exchangeName !== undefined && Object.hasOwn(ATTACHED_STOP_HELD, exchangeName)
    ? ATTACHED_STOP_HELD[exchangeName as ExchangeName]
    : undefined;

/**
 * A held venue that still moves the stop of its own resting entry in place while nothing has filled that entry
 * (TEAL-1075). It stays held above, so a host that does not check the rest keeps refusing: an add may go out only with
 * current order and position lists, the side's own whole-position stop resting, and each entry whose stop must move an
 * open, unfilled limit that shows its stop. The crate's `decide_enforced_risk_opening` is the reference.
 */
export const movesUnfilledEntryStop = (exchangeName: string | undefined): boolean => exchangeName === 'blofin';

/**
 * Venues proven to keep a real full-position stop while the side is flat (design Q8). The bar: the stop still shows
 * in a fresh venue order read taken while the side is proven flat; an id returned by the place call is not enough.
 * None has met it (2026-12-12 probes), so a stop placed while flat stays a planned stop everywhere.
 */
const REAL_STOP_WHILE_FLAT: ReadonlySet<ExchangeName> = new Set<ExchangeName>([]);

/** Whether a stop placed while flat may go to the venue as a real order instead of being held as a planned stop. */
export const placesRealStopWhileFlat = (exchangeName: string): boolean =>
  REAL_STOP_WHILE_FLAT.has(exchangeName as ExchangeName);

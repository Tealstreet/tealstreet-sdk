import type { ExchangeName, Market } from '@tealstreet/safe-cex/src/types';

/**
 * Per-venue facts the enforced-risk hosts need for planned stops (TEAL-465), kept here so web, mobile and the CLI
 * read one answer. Where a stop rides an entry, or rests while flat, is measured on mainnet, never inferred from a builder:
 * evidence lives in `docs/plans/callers/teal-478-attached-stop-scope.md`. Anything not listed, an unknown venue included, reads false,
 * which keeps the gate's fail-closed refusals (`restingNeedsStop`) and holds a stop placed while flat as planned.
 */

type RestingKinds = { readonly limit: boolean; readonly trigger: boolean };

/**
 * Venue and resting kind where the stop the gate names rides the entry: atomic with it and scoped to it, measured live
 * on single entries (TEAL-478). Only Hyperliquid and Bybit linear were also run through a partial fill. A trigger kind is
 * listed only where its stop also covers a part fill (TEAL-1286): Hyperliquid refuses such an order, Bitget's unified
 * account drops the stop unsaid, Phemex's covers the whole position, BloFin and OKX start it on a full fill.
 */
const ATTACHED_STOP_ON_RESTING: Readonly<Partial<Record<ExchangeName, RestingKinds>>> = {
  // 2026-12-09: DOGE 260@0.043846 + 240@0.045721 (`normalTpsl`) left two Stop Market children, `isPositionTpsl`
  // false. The stop stays with the entry but works only once the entry has filled whole, and is cancelled with a
  // part-filled one (2026-12-27, TEAL-1267): the engine then gives the filled part a stop of its own first.
  hyperliquid: { limit: true, trigger: false },
  // 2026-12-09: DOGEUSDT 120@0.0438 + 130@0.0457 left two TP/SL rows, slQty 120 and 130.
  // Listed only once the entry has ended (2026-12-24, TEAL-1292): the lease holder gives a filled part its own stop.
  bitunix: { limit: true, trigger: false },
  // 2026-12-09: DOGE-USDT 0.2@0.04381 + 0.1@0.04573 left two tpsl orders. Split lots each carry the legs.
  // The stop exists only once the entry has filled whole (2026-12-27, TEAL-1292), as on Hyperliquid above.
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
  // 2026-12-27 (TEAL-1286), linear only: a trigger entry kept its stop through edits of its trigger and size, and its fill
  // created a `PartialStopLoss` for the filled size at once. A part-filled limit entry had one for the filled part.
  bybit: { limit: true, trigger: true },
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
  // the stop's row is reduce-only, so it is not read as the entry's
  blofin: 'attachedStopUnread',
  kucoin: 'attachedStopUnread',
};

/** Why auto stop loss cannot move a resting entry's attached stop on this venue; undefined where it can. */
export const attachedStopHeldBy = (exchangeName: string | undefined): AttachedStopHeld | undefined =>
  exchangeName !== undefined && Object.hasOwn(ATTACHED_STOP_HELD, exchangeName)
    ? ATTACHED_STOP_HELD[exchangeName as ExchangeName]
    : undefined;

type EntryKinds = { readonly resting: boolean; readonly market: boolean };

const NONE_REFUSED: EntryKinds = { resting: false, market: false };
const ALL_REFUSED: EntryKinds = { resting: true, market: true };

/**
 * Venues whose engine refuses an entry carrying a stop loss before sending it (TEAL-1038), read from each order builder in
 * `sdk-rs/venues` 2026-12-27. Unlike the lists above, an unlisted venue reads "not refused". Paradex is not here: it
 * refuses only a limit that may rest, states so itself (`refusesRestingEntryLegs`), and hosts place that stop after the
 * fill. Nor is Bitrue: it splits a large entry into orders that each carry the stop.
 */
const ENTRY_STOP_REFUSED: Readonly<Partial<Record<ExchangeName, EntryKinds>>> = {
  // `plan_place`: any order with a stop loss or take profit
  cryptocom: ALL_REFUSED,
  // `place_steps`: the same
  derive: ALL_REFUSED,
  txflow: ALL_REFUSED,
  // `prepare`: only a plain GTC limit is sent
  polymarket: ALL_REFUSED,
  // `prepare_orders`: a limit entry's legs are sent as their own orders; any other entry with one is refused
  kraken: { resting: false, market: true },
};

/** Coinbase's DRB perps go through `trading_drb.rs`, which takes the stop; `trading.rs` refuses it on every other product. */
export const isCoinbaseDrbPerp = (market: Pick<Market, 'id' | 'symbol'>): boolean =>
  [market.id, market.symbol].some((name) => /(-PERP-INTX|_USDC-PERPETUAL)$/.test(name ?? ''));

/** Hyperliquid tests its $10 minimum again as a stop fires, at the market price then, and closes at up to 10% past it. */
const HYPERLIQUID_MINIMUM = 10;
const HYPERLIQUID_FIRED_LIMIT_DISTANCE = 0.1;
/** A small margin, because the exchange values the order at the market price. */
const HYPERLIQUID_MARGIN = 0.01;
/** In whole cents, less float noise, which would cost a whole one. */
const upToCents = (value: number) => Math.ceil(value * 100 - 1e-6) / 100;

/**
 * Per position side, what a stop loss closing only part of the position must be worth at its trigger price for the venue
 * to carry it out; undefined where no such minimum is known (TEAL-1424). A long's stop fires as price falls, so it needs
 * enough left at the end of its range. Hosts pass it as the book's `partialStopMinimum` where auto stop loss does not
 * run: that one keeps a stop for the whole position, which has no minimum.
 */
export const partialStopMinimum = (
  exchangeName: string | undefined,
): { readonly long: number; readonly short: number } | undefined =>
  exchangeName === 'hyperliquid'
    ? {
        long: upToCents(HYPERLIQUID_MINIMUM / (1 - HYPERLIQUID_FIRED_LIMIT_DISTANCE)),
        short: upToCents(HYPERLIQUID_MINIMUM * (1 + HYPERLIQUID_MARGIN)),
      }
    : undefined;

/** Which entries the venue's engine refuses when they carry a stop loss; hosts pass it as the book's `entryStopRefused`. */
export const entryStopRefusedOn = (
  exchangeName: string | undefined,
  market: Pick<Market, 'id' | 'symbol'>,
): EntryKinds => {
  if (exchangeName === 'coinbase') return isCoinbaseDrbPerp(market) ? NONE_REFUSED : ALL_REFUSED;
  return exchangeName !== undefined && Object.hasOwn(ENTRY_STOP_REFUSED, exchangeName)
    ? (ENTRY_STOP_REFUSED[exchangeName as ExchangeName] ?? NONE_REFUSED)
    : NONE_REFUSED;
};

/** The largest native size a market entry can carry its stop loss at: 0 where the venue takes none, else no bound. */
export const marketEntryStopLimit = (
  exchangeName: string | undefined,
  market: Pick<Market, 'id' | 'symbol' | 'limits'>,
): number => {
  if (entryStopRefusedOn(exchangeName, market).market) return 0;
  if (exchangeName !== 'apexomni') return Infinity;
  // ApeX splits an entry above its largest order, and refuses to split one that carries a stop
  const max = market.limits?.amount?.max;
  return typeof max === 'number' && max > 0 ? max : Infinity;
};

/**
 * Venues proven to keep a real full-position stop while the side is flat (design Q8). The bar: the stop still shows
 * in a fresh venue order read taken while the side is proven flat; an id returned by the place call is not enough.
 * None has met it (2026-12-12 probes), so a stop placed while flat stays a planned stop everywhere.
 */
const REAL_STOP_WHILE_FLAT: ReadonlySet<ExchangeName> = new Set<ExchangeName>([]);

/** Whether a stop placed while flat may go to the venue as a real order instead of being held as a planned stop. */
export const placesRealStopWhileFlat = (exchangeName: string): boolean =>
  REAL_STOP_WHILE_FLAT.has(exchangeName as ExchangeName);

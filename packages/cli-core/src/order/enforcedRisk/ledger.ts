import type { ExchangeLike } from '../../types';
import type { Market, Order, OrderFillEvent } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskReservations, ReservationLeg, ReservationOp, SentBrackets } from './policy';

import { fillEventUnits } from '@tealstreet/safe-cex/src/exchanges/fillEventUnits';
import { OrderSide, OrderType } from '@tealstreet/safe-cex/src/types';
import { EMPTY_RESERVATIONS, isWorkingOpeningRow, legPositions, reservationOp } from './policy';

/**
 * The CLI's reservation ledger, one per account (TEAL-471; web's `enforcedRiskReservations.ts`). The state and
 * every step on it are the crate's (`reservationOp`); this holds the instances and feeds the evidence that releases
 * a send: its answer, fills, position frames and fresh venue reads. Nothing here releases on a timer or elapsed
 * time. A restart drops the ledger, and the first gate after it reserves the resting orders again.
 */

/** The fresh reads the release loop needs; the Rust engine exchange implements both. */
export type ReadableExchange = ExchangeLike & {
  refreshAccountOrders?: (symbols?: string[]) => Promise<void>;
};

/** The venue can prove its positions with a read issued now (the engine refuses `readPositions` otherwise). */
export const hasFreshPositionsRead = (exchange: ExchangeLike): boolean => {
  return typeof exchange.readPositions === 'function' && exchange.capabilities?.freshPositions === true;
};

interface Flight {
  readonly account: string;
  readonly symbol: string;
  answered: boolean;
  readAfter?: number;
}

const ledgers = new Map<string, EnforcedRiskReservations>();
const flights = new Map<string, Flight>();
const exchanges = new Map<string, ReadableExchange>();
const readLoops = new Map<string, { timer: ReturnType<typeof setTimeout> | undefined; attempt: number }>();
/** Brackets sent with opening orders, per account and symbol: part of the side's farthest-bracket record. */
const sentBrackets = new Map<string, SentBrackets>();

/**
 * Fills heard on a leg that the position is not yet seen to hold (TEAL-1150). The ledger can match one to an earlier
 * move that was another order's, so the count may be low until the position moves by them, a read asked for after the
 * last one lands, or the leg is flat. Time alone proves nothing.
 */
interface UnprovenFills {
  readonly account: string;
  readonly symbol: string;
  readonly leg: ReservationLeg;
  /** The position when the first was heard; null when it was not known. */
  readonly from: number | null;
  moved: number;
  heardAt: number;
}
const unproven = new Map<string, UnprovenFills>();
let countsProven: ((account: string) => void) | undefined;

/** Called when a read proves an account's counts: the stop it held may move now, with no new row to say so. */
export const onCliCountsProven = (listener: ((account: string) => void) | undefined): void => {
  countsProven = listener;
};

const now = () => Date.now();
const tradeKey = (account: string, symbol: string) => `${account}\u0000${symbol}`;

export const cliLedgerOf = (account: string): EnforcedRiskReservations => ledgers.get(account) ?? EMPTY_RESERVATIONS;

/** The ledger as the crate reads it: null before the account's first gate. */
export const heldCliLedger = (account: string): EnforcedRiskReservations | null => ledgers.get(account) ?? null;

export const writeCliLedger = (account: string, next: EnforcedRiskReservations): void => {
  ledgers.set(account, next);
  for (const [id, flight] of flights)
    if (flight.account === account && !next.sends.some((r) => r.sendId === id)) flights.delete(id);
};

const stepCliLedger = (account: string, op: ReservationOp): void => {
  writeCliLedger(account, reservationOp(heldCliLedger(account), op));
};

export const sentBracketsOf = (account: string, symbol: string): SentBrackets =>
  sentBrackets.get(tradeKey(account, symbol)) ?? {};

/** The crate's bracket record for the trade after an admitted send, stored as it is. */
export const storeSentBrackets = (account: string, symbol: string, record: SentBrackets): void => {
  sentBrackets.set(tradeKey(account, symbol), record);
};

/** The exchange a read for this account goes through: the one its latest gate read. */
export const trackCliExchange = (account: string, exchange: ExchangeLike): void => {
  exchanges.set(account, exchange as ReadableExchange);
};

/** The crate reserved `sendId` in the ledger it returned: track its flight until evidence releases it. */
export const noteCliSendReserved = (account: string, exchange: ExchangeLike, sendId: string, symbol: string): void => {
  exchanges.set(account, exchange as ReadableExchange);
  flights.set(sendId, { account, symbol, answered: false });
};

/** The venue answered with these ids. */
export const answerCliSend = (account: string, sendId: string, venueOrderIds: readonly string[]): void => {
  const at = now();
  stepCliLedger(account, { op: 'acknowledgeSend', id: sendId, ack: { venueOrderIds, readAfter: at } });
  const flight = flights.get(sendId);
  if (flight) {
    flight.answered = true;
    flight.readAfter = at;
  }
  scheduleCliVenueReads(account);
};

/** A timed-out request can still reach the venue inside its receive window; a read must be issued after that. */
const UNANSWERED_READ_MARGIN_MS = 10_000;

/**
 * No usable answer (a timeout, an unknown outcome): the send stays in flight until a read issued past the window.
 * `venueOrderIds` are what it is known to have placed (a bracket's entry beside a failed leg), so its fills bind.
 */
export const unansweredCliSend = (account: string, sendId: string, venueOrderIds: readonly string[] = []): void => {
  const at = now() + UNANSWERED_READ_MARGIN_MS;
  stepCliLedger(account, {
    op: 'acknowledgeSend',
    id: sendId,
    ack: { ...(venueOrderIds.length > 0 ? { venueOrderIds } : {}), readAfter: at },
  });
  const flight = flights.get(sendId);
  if (flight) flight.readAfter = at;
  scheduleCliVenueReads(account);
};

/** Rule 1: thrown before the send, or a definitive refusal. */
export const releaseCliSend = (account: string, sendId: string): void => {
  stepCliLedger(account, { op: 'releaseNotSent', id: sendId });
};

/** `legPositions` of the store, null where it proves nothing: not loaded, or a leg missing from an incomplete list. */
const provenLegs = (exchange: ExchangeLike, symbol: string, market: Market): ReturnType<typeof legPositions> => {
  const { hedged, legs } = legPositions(exchange.store?.positions ?? [], symbol, market);
  const { positions, positionsComplete } = exchange.store?.loaded ?? {};
  const proven = (size: number | null) =>
    positions !== true || (size === 0 && positionsComplete !== true) ? null : size;
  return { hedged, legs: { long: proven(legs.long), short: proven(legs.short), net: proven(legs.net) } };
};

const marketOf = (exchange: ExchangeLike, symbol: string) => exchange.store?.markets?.find((m) => m.symbol === symbol);

/** The account's held fills against the positions the store shows now: the symbols still low, and the keys proven. */
const judgeUnproven = (account: string, exchange: ExchangeLike) => {
  const symbols = new Set<string>();
  const proven: string[] = [];
  for (const [key, held] of unproven) {
    if (held.account !== account) continue;
    const market = marketOf(exchange, held.symbol);
    const position = market ? provenLegs(exchange, held.symbol, market).legs[held.leg] : null;
    const movedBy = held.from === null || position === null ? null : position - held.from;
    const noise = 1e-9 * (Math.abs(position ?? 0) + Math.abs(held.moved));
    // flat proves it too, but not where the fills are still to show
    const closed = position === 0 && held.from !== null && held.from !== 0;
    if (closed || (movedBy !== null && Math.abs(movedBy - held.moved) <= noise)) proven.push(key);
    else symbols.add(held.symbol);
  }
  return { symbols: [...symbols], proven };
};

/** The account's symbols whose count may be low. A read: it settles nothing. */
export const symbolsWithUnprovenFills = (account: string, exchange: ExchangeLike): string[] =>
  judgeUnproven(account, exchange).symbols;

/** The same, forgetting the fills the store proves now: a later move must not bring them back. */
export const unprovenCliFills = (account: string, exchange: ExchangeLike): string[] => {
  const { symbols, proven } = judgeUnproven(account, exchange);
  for (const key of proven) unproven.delete(key);
  return symbols;
};

const noteUnproven = (account: string, symbol: string, leg: ReservationLeg, move: number, from: number | null) => {
  const key = `${tradeKey(account, symbol)}\u0000${leg}`;
  const held = unproven.get(key);
  if (held) {
    held.moved += move;
    held.heardAt = now();
  } else unproven.set(key, { account, symbol, leg, from, moved: move, heardAt: now() });
};

/**
 * Every fill on a gated trade, held or not. Venues whose fill event is not verified as one execution in known
 * units record none (`fillEventUnits`).
 */
export const noteCliFill = (account: string, exchange: ExchangeLike, fill: OrderFillEvent): void => {
  const units = fillEventUnits(exchange.name);
  const market = marketOf(exchange, fill.symbol);
  if (!units || !market || !(fill.amount > 0) || !(fill.price > 0)) return;
  const contractSize = market.contractSize || 1;
  const nativeSize =
    units === 'native' ? fill.amount : (market.isInverse ? fill.amount * fill.price : fill.amount) / contractSize;
  if (!Number.isFinite(nativeSize) || nativeSize <= 0) return;
  const { hedged, legs } = provenLegs(exchange, fill.symbol, market);
  let leg: ReservationLeg = 'net';
  if (hedged) {
    // a hedge fill moves the leg its order targets: an opening buy the long, a closing buy the short
    const reduce = exchange.store?.orders?.find((o) => o.id === fill.orderId)?.reduceOnly;
    if (reduce === undefined) leg = fill.side === OrderSide.Buy ? 'long' : 'short';
    else leg = fill.side === OrderSide.Buy ? (reduce ? 'short' : 'long') : reduce ? 'long' : 'short';
  }
  // a hedge short grows by sells
  const grows = (leg === 'short') === (fill.side === OrderSide.Sell);
  noteUnproven(account, fill.symbol, leg, grows ? nativeSize : -nativeSize, legs[leg]);
  stepCliLedger(account, {
    op: 'recordFill',
    event: {
      account,
      symbol: fill.symbol,
      leg,
      side: fill.side,
      nativeSize,
      price: fill.price,
      ...(fill.orderId !== undefined ? { orderId: String(fill.orderId) } : {}),
      heardAt: now(),
    },
    positionBefore: legs[leg],
  });
  scheduleCliVenueReads(account);
};

/** Rule 3: absorb fills the store position now holds. Run before every gate read. */
export const noteCliPositions = (account: string, exchange: ExchangeLike, symbol: string): void => {
  if (!ledgers.has(account)) return;
  const market = marketOf(exchange, symbol);
  if (!market) return;
  const { legs } = provenLegs(exchange, symbol, market);
  stepCliLedger(account, { op: 'absorbFills', account, symbol, positions: legs });
};

const READ_BACKOFF_MS = [1_500, 3_000, 6_000, 15_000, 30_000, 60_000];

/** A held send a read could release: answered or timed out, and not resting under a live row. */
const readableSymbols = (account: string, orders: readonly Order[]) => {
  const symbols = new Set<string>();
  for (const r of cliLedgerOf(account).sends) {
    if (r.readAfter === undefined || r.pendingAmends?.length) continue;
    const live = orders.some(
      (o) =>
        o.symbol === r.symbol &&
        (r.venueOrderIds.includes(o.id) || (o.clientOrderId !== undefined && r.clientIds.includes(o.clientOrderId))) &&
        isWorkingOpeningRow(
          o,
          r.side,
          orders.filter((row) => row.symbol === r.symbol),
        ),
    );
    if (!live || flights.get(r.sendId)?.answered === false) symbols.add(r.symbol);
  }
  return symbols;
};

/**
 * Rule 4. The proof is the engine's fresh positions read (nuke's): it asks the venue and lands in the store before
 * it resolves. The orders half is only a reconcile ask, so rows may be the engine's copy; that holds for the market
 * sends the CLI gates (a stale row only delays), not for resting ones. `fetchPositions` is never evidence.
 */
const runVenueRead = async (account: string, symbol: string): Promise<void> => {
  const exchange = exchanges.get(account);
  if (!exchange || !hasFreshPositionsRead(exchange) || !exchange.refreshAccountOrders || !exchange.readPositions)
    return;
  const market = marketOf(exchange, symbol);
  if (!market) return;
  const issuedAt = now();
  await exchange.refreshAccountOrders([symbol]);
  await exchange.readPositions();
  if (exchanges.get(account) !== exchange) return;
  exchange.syncAccountState?.();
  const orders = exchange.store?.orders ?? [];
  const { legs } = legPositions(exchange.store?.positions ?? [], symbol, market);
  if (legs.long === null || legs.short === null) return;
  for (const flight of flights.values())
    if (
      flight.account === account &&
      flight.symbol === symbol &&
      flight.readAfter !== undefined &&
      issuedAt >= flight.readAfter
    )
      flight.answered = true;
  stepCliLedger(account, {
    op: 'applyVenueRead',
    account,
    symbol,
    read: {
      issuedAt,
      orders: orders.filter((o) => o.symbol === symbol && o.type !== OrderType.Market),
      positions: legs,
    },
  });
  let proven = false;
  for (const [key, held] of unproven)
    if (held.account === account && held.symbol === symbol && held.heardAt < issuedAt)
      proven = unproven.delete(key) || proven;
  if (proven) countsProven?.(account);
};

const hasReadWork = (account: string): boolean =>
  cliLedgerOf(account).sends.length > 0 || [...unproven.values()].some((held) => held.account === account);

/** Keep reading while a held send could be released by a read; stop once none is. Timers are unref'd. */
export const scheduleCliVenueReads = (account: string): void => {
  if (!hasReadWork(account) || readLoops.has(account)) return;
  const loop: { timer: ReturnType<typeof setTimeout> | undefined; attempt: number } = { timer: undefined, attempt: 0 };
  readLoops.set(account, loop);
  const arm = (delay: number) => {
    loop.timer = setTimeout(tick, delay);
    (loop.timer as { unref?: () => void }).unref?.();
  };
  const tick = async () => {
    loop.timer = undefined;
    try {
      const exchange = exchanges.get(account);
      // without a fresh positions read no read can release anything: fills or a restart must
      const symbols =
        exchange && hasFreshPositionsRead(exchange)
          ? readableSymbols(account, exchange.store?.orders ?? [])
          : new Set<string>();
      if (exchange && hasFreshPositionsRead(exchange))
        for (const symbol of unprovenCliFills(account, exchange)) symbols.add(symbol);
      if (symbols.size === 0) {
        // nothing readable now; a later answer schedules again
        readLoops.delete(account);
        return;
      }
      for (const symbol of symbols) await runVenueRead(account, symbol);
    } catch {
      // a failed read (or a crate step that refused it) proves nothing; the next attempt reads again
    }
    if (!readLoops.has(account) || readLoops.get(account) !== loop) return;
    const delay = READ_BACKOFF_MS[Math.min(loop.attempt, READ_BACKOFF_MS.length - 1)];
    loop.attempt += 1;
    if (hasReadWork(account)) arm(delay);
    else readLoops.delete(account);
  };
  arm(READ_BACKOFF_MS[0]);
};

/** A new sign-in or a test: forget every ledger, record and timer. */
export const resetCliLedgers = (): void => {
  for (const loop of readLoops.values()) if (loop.timer !== undefined) clearTimeout(loop.timer);
  readLoops.clear();
  ledgers.clear();
  flights.clear();
  exchanges.clear();
  sentBrackets.clear();
  unproven.clear();
};

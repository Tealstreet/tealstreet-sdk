// The CLI gate's TypeScript as it shipped before TEAL-751 moved it into the crate, kept here only as the
// parity oracle for `cliFamilies.ts`; nothing else imports it. Change it only with `src/cli_gate.rs`,
// for a deliberate change of the CLI's rule.

import type { ExchangeLike } from '../../../../../packages/cli-core/src/types';
import type { Market, Order, OrderFillEvent, Position } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskReservations,
  NewReservation,
  ReservationLeg,
} from '@tealstreet/script-api-core/src/order/enforcedRiskReservations';

import { fillEventUnits } from '@tealstreet/safe-cex/src/exchanges/fillEventUnits';
import { OrderSide, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { nativePositionSize } from '@tealstreet/safe-cex/src/utils/nativePositionSize';
import { isWorkingOpeningRow } from '@tealstreet/script-api-core/src/order/enforcedRiskAttachedLegs';
import {
  absorbFills,
  acknowledgeSend,
  applyVenueRead,
  NO_RESERVATIONS,
  openFillJournal,
  recordFill,
  releaseNotSent,
  reserveSend,
} from '@tealstreet/script-api-core/src/order/enforcedRiskReservations';

/**
 * The CLI's reservation ledger, one per account (TEAL-471; web's `enforcedRiskReservations.ts`). The state and
 * its rules are the shared core's; this holds the instances and feeds the evidence that releases a send: its
 * answer, fills, position frames and fresh venue reads. Nothing here releases on a timer or elapsed time. A
 * restart drops the ledger, and the first gate after it reserves the resting orders again.
 */

/** The fresh reads the release loop needs; the Rust engine exchange implements both. */
type ReadableExchange = ExchangeLike & {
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
const sentBrackets = new Map<string, { long?: number; short?: number }>();

const now = () => Date.now();
const tradeKey = (account: string, symbol: string) => `${account}\u0000${symbol}`;

export const cliLedgerOf = (account: string): EnforcedRiskReservations => ledgers.get(account) ?? NO_RESERVATIONS;

export const writeCliLedger = (account: string, next: EnforcedRiskReservations): void => {
  ledgers.set(account, next);
  for (const [id, flight] of flights)
    if (flight.account === account && !next.sends.some((r) => r.sendId === id)) flights.delete(id);
};

export const sentBracketsOf = (account: string, symbol: string) => sentBrackets.get(tradeKey(account, symbol)) ?? {};

export const noteSentBracket = (account: string, symbol: string, side: OrderSide, stop: number): void => {
  const key = tradeKey(account, symbol);
  const record = { ...(sentBrackets.get(key) ?? {}) };
  if (side === OrderSide.Buy) record.long = record.long === undefined ? stop : Math.min(record.long, stop);
  else record.short = record.short === undefined ? stop : Math.max(record.short, stop);
  sentBrackets.set(key, record);
};

/** The exchange a read for this account goes through: the one its latest gate read. */
export const trackCliExchange = (account: string, exchange: ExchangeLike): void => {
  exchanges.set(account, exchange as ReadableExchange);
};

/** Admission: reserve every row in the same synchronous step as the decision. */
export const reserveCliSends = (account: string, exchange: ExchangeLike, rows: readonly NewReservation[]): void => {
  let next = cliLedgerOf(account);
  const at = now();
  for (const row of rows) {
    next = reserveSend(next, row);
    // a position frame can beat the fill event: the journal starts from the position before the send (TEAL-1150)
    const market = marketOf(exchange, row.symbol);
    const position = market ? provenLegs(exchange, row.symbol, market).legs[row.leg] : null;
    next = openFillJournal(next, { account, symbol: row.symbol, leg: row.leg, position, at });
  }
  writeCliLedger(account, next);
  exchanges.set(account, exchange as ReadableExchange);
  for (const row of rows) flights.set(row.sendId, { account, symbol: row.symbol, answered: false });
};

/** The venue answered with these ids. */
export const answerCliSend = (account: string, sendId: string, venueOrderIds: readonly string[]): void => {
  const at = now();
  writeCliLedger(account, acknowledgeSend(cliLedgerOf(account), sendId, { venueOrderIds, readAfter: at }));
  const flight = flights.get(sendId);
  if (flight) {
    flight.answered = true;
    flight.readAfter = at;
  }
  scheduleCliVenueReads(account);
};

/** A timed-out request can still reach the venue inside its receive window; a read must be issued after that. */
const UNANSWERED_READ_MARGIN_MS = 10_000;

/** No usable answer (a timeout, an unknown outcome): the send stays in flight until a read issued past the window. */
export const unansweredCliSend = (account: string, sendId: string): void => {
  const at = now() + UNANSWERED_READ_MARGIN_MS;
  writeCliLedger(account, acknowledgeSend(cliLedgerOf(account), sendId, { readAfter: at }));
  const flight = flights.get(sendId);
  if (flight) flight.readAfter = at;
  scheduleCliVenueReads(account);
};

/** Rule 1: thrown before the send, or a definitive refusal. */
export const releaseCliSend = (account: string, sendId: string): void => {
  writeCliLedger(account, releaseNotSent(cliLedgerOf(account), sendId));
};

/**
 * Web's `isHedgedTrade` (TEAL-1252, TEAL-1266): the one rule for the leg an order is held on and the leg its fill is
 * booked on. A listed hedge row, else what the ledger holds on the symbol, else a one-way row, else the account's mode.
 */
export const isHedgedTrade = (account: string, exchange: ExchangeLike, symbol: string): boolean => {
  const rows = (exchange.store?.positions ?? []).filter((p) => p.symbol === symbol);
  if (rows.some((p) => p.positionMode === PositionMode.Hedged)) return true;
  const { sends, journals } = cliLedgerOf(account);
  const held = [...sends, ...journals].find((item) => item.symbol === symbol);
  if (held) return held.leg !== 'net';
  return rows.length === 0 && exchange.store?.options?.isHedged === true;
};

/** The store's native size per leg for one symbol; null where a row's size cannot be read. */
export const legPositions = (positions: readonly Position[], symbol: string, market: Market) => {
  const rows = positions.filter((p) => p.symbol === symbol);
  const sizeOf = (side: PositionSide) => {
    let total = 0;
    for (const row of rows.filter((p) => p.side === side)) {
      const size = nativePositionSize(row, market);
      if (size === null) return null;
      total += size;
    }
    return total;
  };
  const long = sizeOf(PositionSide.Long);
  const short = sizeOf(PositionSide.Short);
  return {
    legs: { long, short, net: long === null || short === null ? null : long - short } as Record<
      ReservationLeg,
      number | null
    >,
  };
};

/**
 * `legPositions` of the store, null where it proves nothing: not loaded, out of date (the engine keeps
 * `positionsComplete` through a stream gap), or a leg missing from an incomplete list.
 */
const provenLegs = (exchange: ExchangeLike, symbol: string, market: Market): ReturnType<typeof legPositions> => {
  const { legs } = legPositions(exchange.store?.positions ?? [], symbol, market);
  const { positions, positionsComplete, positionsStale } = exchange.store?.loaded ?? {};
  const proven = (size: number | null) =>
    positions !== true || positionsStale === true || (size === 0 && positionsComplete !== true) ? null : size;
  return { legs: { long: proven(legs.long), short: proven(legs.short), net: proven(legs.net) } };
};

const marketOf = (exchange: ExchangeLike, symbol: string) => exchange.store?.markets?.find((m) => m.symbol === symbol);

/**
 * Every fill on a governed trade, held or not (the caller checks governance). Venues whose fill event is not
 * verified as one execution in known units record none (`fillEventUnits`).
 */
export const noteCliFill = (account: string, exchange: ExchangeLike, fill: OrderFillEvent): void => {
  const units = fillEventUnits(exchange.name);
  const market = marketOf(exchange, fill.symbol);
  if (!units || !market || !(fill.amount > 0) || !(fill.price > 0)) return;
  const contractSize = market.contractSize || 1;
  const nativeSize =
    units === 'native' ? fill.amount : (market.isInverse ? fill.amount * fill.price : fill.amount) / contractSize;
  if (!Number.isFinite(nativeSize) || nativeSize <= 0) return;
  const { legs } = provenLegs(exchange, fill.symbol, market);
  const hedged = isHedgedTrade(account, exchange, fill.symbol);
  let leg: ReservationLeg = 'net';
  if (hedged) {
    // a hedge fill moves the leg its order targets: an opening buy the long, a closing buy the short
    const reduce = exchange.store?.orders?.find((o) => o.id === fill.orderId)?.reduceOnly;
    if (reduce === undefined) leg = fill.side === OrderSide.Buy ? 'long' : 'short';
    else leg = fill.side === OrderSide.Buy ? (reduce ? 'short' : 'long') : reduce ? 'long' : 'short';
  }
  writeCliLedger(
    account,
    recordFill(
      cliLedgerOf(account),
      {
        account,
        symbol: fill.symbol,
        leg,
        side: fill.side,
        nativeSize,
        price: fill.price,
        ...(fill.orderId !== undefined ? { orderId: String(fill.orderId) } : {}),
        heardAt: now(),
      },
      legs[leg],
    ),
  );
};

/** Rule 3: absorb fills the store position now holds. Run before every gate read. */
export const noteCliPositions = (account: string, exchange: ExchangeLike, symbol: string): void => {
  const ledger = ledgers.get(account);
  if (!ledger) return;
  const market = marketOf(exchange, symbol);
  if (!market) return;
  const { legs } = provenLegs(exchange, symbol, market);
  writeCliLedger(account, absorbFills(ledger, account, symbol, legs));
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
        isWorkingOpeningRow(o, r.side, orders) &&
        (r.venueOrderIds.includes(o.id) || (o.clientOrderId !== undefined && r.clientIds.includes(o.clientOrderId))),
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
  writeCliLedger(
    account,
    applyVenueRead(cliLedgerOf(account), account, symbol, {
      issuedAt,
      orders: orders.filter((o) => o.symbol === symbol && o.type !== OrderType.Market),
      positions: legs,
    }),
  );
};

/** Keep reading while a held send could be released by a read; stop once none is. Timers are unref'd. */
export const scheduleCliVenueReads = (account: string): void => {
  if (cliLedgerOf(account).sends.length === 0 || readLoops.has(account)) return;
  const loop: { timer: ReturnType<typeof setTimeout> | undefined; attempt: number } = { timer: undefined, attempt: 0 };
  readLoops.set(account, loop);
  const arm = (delay: number) => {
    loop.timer = setTimeout(tick, delay);
    (loop.timer as { unref?: () => void }).unref?.();
  };
  const tick = async () => {
    loop.timer = undefined;
    const exchange = exchanges.get(account);
    // without a fresh positions read no read can release anything: fills or a restart must
    const symbols =
      exchange && hasFreshPositionsRead(exchange)
        ? readableSymbols(account, exchange.store?.orders ?? [])
        : new Set<string>();
    if (symbols.size === 0) {
      // nothing readable now; a later answer schedules again
      readLoops.delete(account);
      return;
    }
    try {
      for (const symbol of symbols) await runVenueRead(account, symbol);
    } catch {
      // a failed read proves nothing; the next attempt reads again
    } finally {
      const delay = READ_BACKOFF_MS[Math.min(loop.attempt, READ_BACKOFF_MS.length - 1)];
      loop.attempt += 1;
      if (readLoops.get(account) === loop && cliLedgerOf(account).sends.length > 0) arm(delay);
      else readLoops.delete(account);
    }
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
};

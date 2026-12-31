import type { ExchangeLike } from '../../types';
import type { Market, Order, OrderFillEvent } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskReservation,
  EnforcedRiskReservations,
  ReservationLeg,
  ReservationOp,
  SentBrackets,
} from './policy';

import { fillNativeSize } from '@tealstreet/safe-cex/src/exchanges/fillEventUnits';
import { OrderSide, OrderStatus, OrderType } from '@tealstreet/safe-cex/src/types';
import { createEvidenceReads } from '@tealstreet/script-api-core/src/order/evidenceReads';
import { cliTradeSpec, nativeRemainingOf } from './book';
import { cliEnforcedRiskHost } from './host';
import { EMPTY_RESERVATIONS, isHedgedTrade, isWorkingOpeningRow, legPositions, reservationOp } from './policy';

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
  /** The position when the first was heard; null when it was not known, or a stream gap came since. */
  from: number | null;
  moved: number;
  heardAt: number;
  /** The same on the engine's clock, which dates its reads and may be ahead of this one or behind. */
  heardOnEngine: number | undefined;
  /** False once one was sized by a stand-in price, or not at all: then no move proves them, only a read. */
  exact: boolean;
  /** One had no size at all. */
  unsized: boolean;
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

/** The exchange a read for this account goes through: the one its latest gate read. Its lists are watched from here. */
export const trackCliExchange = (account: string, exchange: ExchangeLike): void => {
  exchanges.set(account, exchange as ReadableExchange);
  followCliStore(account, exchange);
};

/** The crate reserved `sendId` in the ledger it returned: track its flight until evidence releases it. */
export const noteCliSendReserved = (account: string, exchange: ExchangeLike, sendId: string, symbol: string): void => {
  trackCliExchange(account, exchange);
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

/** The engine marks both lists out of date when the stream drops, until each has been read again. */
const positionsCurrent = (exchange: ExchangeLike): boolean => {
  const loaded = exchange.store?.loaded;
  return loaded?.positions === true && loaded.positionsStale !== true;
};
const ordersCurrent = (exchange: ExchangeLike | undefined): boolean => {
  const loaded = exchange?.store?.loaded;
  return loaded?.orders === true && loaded.ordersStale !== true;
};

const marketOf = (exchange: ExchangeLike, symbol: string) => exchange.store?.markets?.find((m) => m.symbol === symbol);

/**
 * What this process last saw of an account's lists (TEAL-1099; the box's `LandedFills`). A stream gap leaves the rows as
 * they were, so from the last current list to the next nothing is settled: a move between them may be another order's.
 */
interface ListWatch {
  /** Undefined once that connection was closed. */
  exchange?: ExchangeLike;
  readonly unsubscribe: () => void;
  /** The private stream's closes: one that came and went between two looks is a gap too. */
  closes?: number;
  /** When the positions list was last seen current, and since when it has been. */
  currentAt: number;
  currentSince?: number;
  /** Since when both the positions and the orders list have been current: before that no order is let go. */
  bothSince?: number;
  /** The last gap's `currentAt`, until every leg is settled. */
  gapFrom?: number;
  orders?: readonly Order[];
  /** Rows that left in a gap while their market was not loaded, and the markets they were looked for in. */
  unread: readonly Order[];
  markets?: unknown;
  positions?: unknown;
  loaded?: string;
  /** Another connection than the last look's: a gap still to be opened. */
  switched: boolean;
  /** Sends counted for opening rows that left during a gap, and whether the hold itself reserved them. */
  held: ReadonlyMap<string, boolean>;
  /** Each held symbol and side, since when, and whether the trader was told. */
  readonly holds: Map<string, CliHeldOrders & { count: number; told: boolean }>;
  /** The refused step already reported, until a look succeeds. */
  failed?: string;
}

/** Orders on one side that left the list during a lost connection and still count. */
export interface CliHeldOrders {
  readonly symbol: string;
  readonly side: 'long' | 'short';
  readonly since: number;
  /** The most orders held at once since then. */
  readonly count: number;
}
const watches = new Map<string, ListWatch>();

const subscribeStore = (exchange: ExchangeLike, onUpdate: () => void): (() => void) => {
  const store = exchange.store as { subscribe?: (listener: () => void) => () => void } | undefined;
  if (typeof store?.subscribe === 'function') return store.subscribe(onUpdate);
  exchange.emitter?.on?.('update', onUpdate);
  return () => exchange.emitter?.off?.('update', onUpdate);
};

const watchOf = (account: string, exchange: ExchangeLike): ListWatch => {
  const known = watches.get(account);
  if (known?.exchange === exchange) return known;
  known?.unsubscribe();
  const watch: ListWatch = {
    exchange,
    unsubscribe: subscribeStore(exchange, () => {
      if (watches.get(account) === watch) followCliStore(account, exchange);
    }),
    currentAt: 0,
    // its list may be older than what the last connection heard, so it proves none of it
    switched: known !== undefined,
    orders: known?.orders,
    unread: known?.unread ?? [],
    held: known?.held ?? new Map(),
    holds: known?.holds ?? new Map(),
  };
  watches.set(account, watch);
  return watch;
};

const openGap = (account: string, watch: ListWatch): void => {
  if (ledgers.has(account)) stepCliLedger(account, { op: 'positionsGap', account });
  for (const held of unproven.values()) if (held.account === account) held.from = null;
  watch.gapFrom = watch.currentAt;
  watch.currentSince = undefined;
  watch.bothSince = undefined;
  watch.switched = false;
};

const stillHeld = (account: string, held: Iterable<readonly [string, boolean]>): Map<string, boolean> => {
  const sends = new Set(cliLedgerOf(account).sends.map((r) => r.sendId));
  return new Map([...held].filter(([id]) => sends.has(id)));
};

const isSendOf = (r: EnforcedRiskReservation, o: Order): boolean =>
  r.venueOrderIds.includes(o.id) || (o.clientOrderId !== undefined && r.clientIds.includes(o.clientOrderId));

const isOpenRow = (o: Order): boolean => o.status !== OrderStatus.Closed && o.status !== OrderStatus.Canceled;

/** A counted order that rested is gone from the list: only a read lets it go, and nothing else would ask for one. */
const countedOrderLeft = (account: string, before: readonly Order[], after: readonly Order[]): boolean => {
  const { sends } = cliLedgerOf(account);
  if (sends.length === 0) return false;
  const open = new Set(after.filter(isOpenRow).map((o) => o.id));
  return before.some((o) => isOpenRow(o) && !open.has(o.id) && sends.some((r) => isSendOf(r, o)));
};

/** The sends the gate is told are held: an order they make smaller, or refuse, says so. None while the orders load. */
export const heldCliSends = (account: string): string[] => {
  const watch = watches.get(account);
  return watch && ordersCurrent(watch.exchange) ? [...stillHeld(account, watch.held).keys()] : [];
};

/** What still counts for orders that left the list during a lost connection. */
export const heldCliOrders = (account: string): CliHeldOrders[] =>
  [...(watches.get(account)?.holds.values() ?? [])].map(({ symbol, side, since, count }) => ({
    symbol,
    side,
    since,
    count,
  }));

/** Prints a line while the mode is on; settings that can't be read may have it on. */
const tell = (message: string): void => {
  const host = cliEnforcedRiskHost();
  if (!host) return;
  try {
    const read = host.readSettings();
    if (read.status === 'off' || !read.settings.enabled) return;
  } catch {
    // unreadable: the line is still true
  }
  host.report(message);
};

/** A reconnect often settles a missing order within a moment: only one that lasts is worth a line. */
const HOLD_NOTICE_MS = 3_000;

const noteHolds = (account: string, watch: ListWatch): void => {
  watch.held = stillHeld(account, watch.held);
  const { holds } = watch;
  const at = now();
  // a row missing from a list still being read has not left
  const listed = ordersCurrent(watch.exchange);
  const counts = new Map<string, number>();
  for (const { sendId, symbol, side: orderSide } of cliLedgerOf(account).sends) {
    if (!watch.held.has(sendId)) continue;
    const side = orderSide === OrderSide.Buy ? 'long' : 'short';
    const key = `${symbol}\u0000${side}`;
    counts.set(key, (counts.get(key) ?? 0) + 1);
    if (holds.has(key) || !listed) continue;
    holds.set(key, { symbol, side, since: at, count: 0, told: false });
    const timer = setTimeout(() => {
      if (watches.get(account) === watch) noteHolds(account, watch);
    }, HOLD_NOTICE_MS);
    (timer as { unref?: () => void }).unref?.();
  }
  for (const [key, hold] of holds) {
    const { symbol, side } = hold;
    const count = counts.get(key);
    if (count !== undefined) hold.count = Math.max(hold.count, count);
    const many = hold.count > 1;
    if (count === undefined) {
      holds.delete(key);
      if (hold.told)
        tell(
          many
            ? `${account}: the missing ${symbol} ${side} orders are settled and no longer held.`
            : `${account}: the missing ${symbol} ${side} order is settled and no longer held.`,
        );
    } else if (!hold.told && listed && at - hold.since >= HOLD_NOTICE_MS) {
      hold.told = true;
      tell(
        `${account}: ${many ? `${hold.count} ${symbol} ${side} orders` : `a ${symbol} ${side} order`} disappeared while ` +
          `the connection was down and may have filled. ${many ? 'They still count' : 'It still counts'} toward your ` +
          `max loss until the exchange shows your ${symbol} position or confirms there is none.`,
      );
    }
  }
};

/**
 * Keeps the opening rows that left while either list is out of date: any of them may have filled unheard. Answers those
 * whose market is not loaded yet, for the next look.
 */
const holdUnlisted = (account: string, watch: ListWatch, before: readonly Order[]): Order[] => {
  const { exchange } = watch;
  if (!exchange) return [...before];
  const listed = exchange.store?.orders ?? [];
  const heldSymbols = cliLedgerOf(account)
    .sends.filter((r) => watch.held.has(r.sendId))
    .map((r) => r.symbol);
  for (const symbol of new Set([...before.map((o) => o.symbol), ...heldSymbols])) {
    const market = marketOf(exchange, symbol);
    if (!market) continue;
    const had = new Set(cliLedgerOf(account).sends.map((r) => r.sendId));
    const rows = before.filter((o) => o.symbol === symbol);
    const trade = cliTradeSpec(exchange, market);
    stepCliLedger(account, {
      op: 'holdUnlisted',
      account,
      trade,
      before: { ...trade, orders: rows, nativeRemaining: nativeRemainingOf(rows) },
      held: [...watch.held].flatMap(([id, reserved]) => (reserved ? [id] : [])),
      at: now(),
    });
    const open = listed.filter(isOpenRow);
    const held = new Map(watch.held);
    for (const r of cliLedgerOf(account).sends) {
      if (r.symbol !== symbol) continue;
      if (!had.has(r.sendId)) held.set(r.sendId, true);
      // counted already, by its own send or an earlier gate: the same list settles it, unless its row is back
      else if (open.some((o) => isSendOf(r, o))) held.delete(r.sendId);
      else if (!r.pendingAmends?.length && rows.some((o) => isSendOf(r, o)) && !held.has(r.sendId))
        held.set(r.sendId, false);
    }
    watch.held = stillHeld(account, held);
  }
  if (watch.held.size > 0) scheduleCliVenueReads(account);
  return before.filter((o) => !listed.some((row) => row.id === o.id) && !marketOf(exchange, o.symbol));
};

/**
 * The positions list is current: it proves the fills on each leg it shows. The orders held on that leg go only once the
 * orders list is current too, since until then a missing row may still rest. True once nothing waits any more.
 */
const settleGap = (account: string, watch: ListWatch, gapFrom: number): boolean => {
  const { exchange } = watch;
  if (!exchange) return false;
  const waiting = () => {
    const { sends, journals } = cliLedgerOf(account);
    const symbols = new Set(sends.filter((r) => watch.held.has(r.sendId)).map((r) => r.symbol));
    for (const journal of journals) if (journal.baseline === null && journal.symbol) symbols.add(journal.symbol);
    for (const fills of unproven.values())
      if (fills.account === account && fills.from === null) symbols.add(fills.symbol);
    return symbols;
  };
  const both = watch.bothSince !== undefined;
  let proven = false;
  for (const symbol of waiting()) {
    const market = marketOf(exchange, symbol);
    if (!market) continue;
    const { legs } = provenLegs(exchange, symbol, market);
    if (ledgers.has(account))
      stepCliLedger(account, {
        op: 'currentList',
        account,
        symbol,
        asOf: gapFrom,
        positions: legs,
        held: both ? [...watch.held.keys()] : [],
      });
    for (const [key, fills] of unproven) {
      if (fills.account !== account || fills.symbol !== symbol || fills.from !== null || legs[fills.leg] === null)
        continue;
      if (fills.heardAt <= gapFrom) proven = unproven.delete(key) || proven;
      else fills.from = legs[fills.leg];
    }
  }
  const released = stillHeld(account, watch.held).size < watch.held.size;
  watch.held = stillHeld(account, watch.held);
  if (proven || released) countsProven?.(account);
  return both && waiting().size === 0;
};

/**
 * Takes in what the store shows of the account's lists. Run on every store change, and before anything reads the
 * ledger: a gap no look saw would be taken for a move.
 */
export const noteCliStore = (account: string, exchange: ExchangeLike): void => {
  const watch = watchOf(account, exchange);
  const store = exchange.store ?? {};
  const { loaded } = store;
  const current = positionsCurrent(exchange);
  const ordered = ordersCurrent(exchange);
  const closes = store.socketHealth?.privateCloseCountTotal;
  const missed = watch.closes !== undefined && closes !== undefined && closes !== watch.closes;
  const outdated = loaded?.positionsStale === true && watch.gapFrom === undefined;
  if (watch.switched || missed || outdated || (!current && watch.currentSince !== undefined)) openGap(account, watch);
  // the orders list alone: its missing rows may still rest, and the positions prove what they did
  if (!ordered && watch.bothSince !== undefined) {
    watch.gapFrom ??= watch.currentAt;
    watch.bothSince = undefined;
  }
  watch.closes = closes;
  const orders = store.orders ?? [];
  if (watch.orders !== orders && countedOrderLeft(account, watch.orders ?? [], orders)) venueReads.soon(account);
  const seen = JSON.stringify([current, loaded?.positionsComplete, ordered]);
  const reordered = watch.orders !== orders;
  const changed = watch.positions !== store.positions || watch.loaded !== seen || reordered;
  // before the first current list there is no gap: the rows are only being loaded
  const inGap = watch.gapFrom !== undefined && watch.bothSince === undefined;
  if (inGap && (reordered || (watch.unread.length > 0 && watch.markets !== store.markets)))
    watch.unread = holdUnlisted(account, watch, [...(watch.orders ?? []), ...watch.unread]);
  if (current) {
    watch.currentSince ??= now();
    if (ordered) watch.bothSince ??= now();
    if (watch.gapFrom !== undefined && (changed || missed) && settleGap(account, watch, watch.gapFrom))
      watch.gapFrom = undefined;
    watch.currentAt = now();
  }
  watch.orders = orders;
  watch.markets = store.markets;
  watch.positions = store.positions;
  watch.loaded = seen;
  noteHolds(account, watch);
};

/** `noteCliStore` where nothing waits on the answer: a step the engine refuses is told once, and taken again later. */
export const followCliStore = (account: string, exchange: ExchangeLike): void => {
  const watch = watchOf(account, exchange);
  try {
    noteCliStore(account, exchange);
    watch.failed = undefined;
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    if (watch.failed === message) return;
    watch.failed = message;
    tell(`Enforced risk mode could not follow the orders and positions of ${account}: ${message}`);
  }
};

/** The connection was closed: stop watching it. What it showed last stays, for the account's next one. */
export const forgetCliExchange = (exchange: ExchangeLike): void => {
  for (const watch of watches.values()) {
    if (watch.exchange !== exchange) continue;
    watch.unsubscribe();
    watch.exchange = undefined;
  }
  for (const [account, held] of exchanges) if (held === exchange) exchanges.delete(account);
};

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
    if (closed || (held.exact && movedBy !== null && Math.abs(movedBy - held.moved) <= noise)) proven.push(key);
    else symbols.add(held.symbol);
  }
  return { symbols: [...symbols], proven };
};

/** The account's symbols whose count may be low. A read: it settles nothing. */
export const symbolsWithUnprovenFills = (account: string, exchange: ExchangeLike): string[] =>
  judgeUnproven(account, exchange).symbols;

/**
 * A positions read asked for after a fill of uncertain size holds it, whichever way the position went. The engine reads
 * the positions on its own on every exchange and dates each read, also where none can be asked for (KuCoin, MEXC).
 */
const settleByDatedRead = (account: string, exchange: ExchangeLike): void => {
  const uncertain = [...unproven].filter(([, held]) => held.account === account && !held.exact);
  if (uncertain.length === 0) return;
  const readAt = exchange.getHealth?.()?.positionsRequestedAt ?? undefined;
  const read = uncertain.filter(
    ([, held]) => readAt !== undefined && held.heardOnEngine !== undefined && held.heardOnEngine < readAt,
  );
  if (read.length === 0) return;
  // the read may be ahead of what this store shows
  exchange.syncAccountState?.();
  let proven = false;
  for (const [key, { symbol, leg, heardAt }] of read) {
    const market = marketOf(exchange, symbol);
    const size = market && provenLegs(exchange, symbol, market).legs[leg];
    if (size === undefined || size === null) continue;
    // the ledger keeps this process's clock: the read holds the side up to its last fill
    const positions = { long: null, short: null, net: null, [leg]: size };
    if (ledgers.has(account))
      stepCliLedger(account, { op: 'currentList', account, symbol, asOf: heardAt, positions, held: [], read: true });
    unproven.delete(key);
    proven = true;
  }
  if (proven) countsProven?.(account);
};

/** The same after taking in the store, forgetting the fills it proves now: a later move must not bring them back. */
export const unprovenCliFills = (account: string, exchange: ExchangeLike): string[] => {
  noteCliStore(account, exchange);
  settleByDatedRead(account, exchange);
  const { symbols, proven } = judgeUnproven(account, exchange);
  for (const key of proven) unproven.delete(key);
  return symbols;
};

/** Whether a fill on the symbol has no certain size yet: `unsized` when nothing says how much one filled. */
export const uncertainCliFill = (account: string, symbol: string): 'guessed' | 'unsized' | undefined => {
  let found: 'guessed' | undefined;
  for (const held of unproven.values()) {
    if (held.account !== account || held.symbol !== symbol || held.exact) continue;
    if (held.unsized) return 'unsized';
    found = 'guessed';
  }
  return found;
};

const FILL_SIZE_POLL_MS = 25;

/** Waits until every fill on the symbol has a certain size, no longer than `until`, with the read that proves it asked at once. */
export const awaitCliFillSizes = async (
  account: string,
  exchange: ExchangeLike,
  symbol: string,
  until: number,
): Promise<void> => {
  if (!uncertainCliFill(account, symbol)) return;
  trackCliExchange(account, exchange);
  venueReads.soon(account, 1);
  while (now() < until) {
    await new Promise((resolve) => setTimeout(resolve, Math.min(FILL_SIZE_POLL_MS, until - now())));
    unprovenCliFills(account, exchange);
    if (!uncertainCliFill(account, symbol)) return;
  }
};

/** A `move` of 0 is a fill nothing could size: answers whether it is the first of them. */
const noteUnproven = (
  account: string,
  symbol: string,
  leg: ReservationLeg,
  move: number,
  from: number | null,
  heardAt: number,
  heardOnEngine: number | undefined,
  exact: boolean,
): boolean => {
  const key = `${tradeKey(account, symbol)}\u0000${leg}`;
  const held = unproven.get(key);
  const first = move === 0 && !held?.unsized;
  if (held) {
    held.moved += move;
    held.heardAt = heardAt;
    held.heardOnEngine = heardOnEngine;
    held.exact &&= exact;
    held.unsized ||= move === 0;
  } else {
    const unsized = move === 0;
    unproven.set(key, { account, symbol, leg, from, moved: move, heardAt, heardOnEngine, exact, unsized });
  }
  return first;
};

/**
 * Every fill on a gated trade, held or not. Venues whose fill event is not verified as one execution in known
 * units record none (`fillEventUnits`).
 */
export const noteCliFill = (account: string, exchange: ExchangeLike, fill: OrderFillEvent): void => {
  // the rows as they were: an order that left with this fill still says at what price it was
  const left = watches.get(account)?.orders ?? [];
  // a store step that fails never loses the fill
  followCliStore(account, exchange);
  const watch = watchOf(account, exchange);
  const current = watch.currentSince !== undefined;
  // a list asked for after a gap holds what was heard before it, never what was heard in it, the same moment included
  const heardAt = current ? now() : Math.max(now(), watch.currentAt + 1);
  if (current) watch.currentAt = heardAt;
  const market = marketOf(exchange, fill.symbol);
  if (!market) return;
  const order = [...(exchange.store?.orders ?? []), ...left].find((o) => o.id === fill.orderId);
  const ticker = exchange.store?.tickers?.find((t) => t.symbol === fill.symbol);
  const filled = fillNativeSize(exchange.name, market, fill, [order?.price, ticker?.mark, ticker?.last]);
  if (!filled) return;
  const { size: nativeSize, exact } = filled;
  const { legs } = provenLegs(exchange, fill.symbol, market);
  const hedged = isHedgedTrade({
    positions: (exchange.store?.positions ?? []).filter((p) => p.symbol === fill.symbol),
    symbol: fill.symbol,
    ledger: heldCliLedger(account),
    accountHedged: exchange.store?.options?.isHedged === true,
  });
  let leg: ReservationLeg = 'net';
  if (hedged) {
    // a hedge fill moves the leg its order targets: an opening buy the long, a closing buy the short
    const reduce = order?.reduceOnly;
    if (reduce === undefined) leg = fill.side === OrderSide.Buy ? 'long' : 'short';
    else leg = fill.side === OrderSide.Buy ? (reduce ? 'short' : 'long') : reduce ? 'long' : 'short';
  }
  // a hedge short grows by sells
  const grows = (leg === 'short') === (fill.side === OrderSide.Sell);
  const move = grows ? nativeSize : -nativeSize;
  const heardOnEngine = exchange.engineTime?.();
  const firstUnsized = noteUnproven(account, fill.symbol, leg, move, legs[leg], heardAt, heardOnEngine, exact);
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
      heardAt,
    },
    positionBefore: legs[leg],
  });
  // nothing counts for it, so the position is read as soon as a read can prove it
  if (firstUnsized) venueReads.soon(account, 1);
  else scheduleCliVenueReads(account);
};

/** Rule 3: absorb fills the store position now holds. Run before every gate read. */
export const noteCliPositions = (account: string, exchange: ExchangeLike, symbol: string): void => {
  noteCliStore(account, exchange);
  if (!ledgers.has(account)) return;
  const market = marketOf(exchange, symbol);
  if (!market) return;
  const { legs } = provenLegs(exchange, symbol, market);
  stepCliLedger(account, { op: 'absorbFills', account, symbol, positions: legs });
};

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
 * sends the CLI gates (a stale row only delays), not for resting ones. `fetchPositions` is never evidence. An answer
 * to a read sent before both lists were current again proves nothing (TEAL-1099), and a leg it can't read stays held.
 */
const runVenueRead = async (account: string, symbol: string): Promise<void> => {
  const exchange = exchanges.get(account);
  if (!exchange || !hasFreshPositionsRead(exchange) || !exchange.refreshAccountOrders || !exchange.readPositions)
    return;
  const market = marketOf(exchange, symbol);
  if (!market) return;
  const issuedAt = now();
  await exchange.refreshAccountOrders([symbol]);
  const answer = (await exchange.readPositions()) as { readonly skipped?: readonly string[] } | undefined;
  if (exchanges.get(account) !== exchange || answer?.skipped?.includes(symbol)) return;
  exchange.syncAccountState?.();
  noteCliStore(account, exchange);
  const since = watches.get(account)?.bothSince;
  if (since === undefined || since > issuedAt) return;
  const orders = exchange.store?.orders ?? [];
  const { legs } = legPositions(exchange.store?.positions ?? [], symbol, market);
  for (const flight of flights.values())
    if (
      legs.net !== null &&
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
  const watch = watches.get(account);
  if (watch) noteHolds(account, watch);
  let proven = false;
  for (const [key, held] of unproven)
    if (held.account === account && held.symbol === symbol && held.heardAt < issuedAt && legs[held.leg] !== null)
      proven = unproven.delete(key) || proven;
  if (proven) countsProven?.(account);
};

const hasReadWork = (account: string): boolean =>
  cliLedgerOf(account).sends.length > 0 || [...unproven.values()].some((held) => held.account === account);

const venueReads = createEvidenceReads({
  hasWork: hasReadWork,
  plan: (account) => {
    const exchange = exchanges.get(account);
    // without a fresh positions read no read can release anything: fills or a restart must
    if (!exchange || !hasFreshPositionsRead(exchange)) return {};
    const symbols = readableSymbols(account, exchange.store?.orders ?? []);
    for (const symbol of unprovenCliFills(account, exchange)) symbols.add(symbol);
    // nothing readable now; a later answer schedules again
    if (symbols.size === 0) return {};
    return {
      read: async () => {
        for (const symbol of symbols) await runVenueRead(account, symbol);
      },
    };
  },
});

/** Keep reading while a held send could be released by a read; stop once none is. */
export const scheduleCliVenueReads = (account: string): void => venueReads.start(account);

/** A new sign-in or a test: forget every ledger, record and timer. */
export const resetCliLedgers = (): void => {
  venueReads.stop();
  for (const watch of watches.values()) watch.unsubscribe();
  watches.clear();
  ledgers.clear();
  flights.clear();
  exchanges.clear();
  sentBrackets.clear();
  unproven.clear();
};

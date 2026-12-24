import type { ExchangeLike } from '../types';
import type { CommandOutcome, SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import type { Order, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';

import { OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { hasFreshPositionsRead } from './enforcedRisk/ledger';
import { hasOnlySizedMarketStops } from './wholeStop';
import { attachedLegEntry } from '@tealstreet/script-api-core/src/order/attachedLegs';

/** How long an accepted stop may take to appear among the open orders, as in auto stop loss (TEAL-1087). */
const LISTED_WAIT_MS = 10_000;
const LISTED_POLL_MS = 100;
/** Between two reads of the open orders, when the first one came too early to show the stop. */
const READ_AGAIN_MS = 1_000;

// BingX edits a stop by cancelling it, and never puts it back when the replacement fails (#3828).
// Derive edits only limit orders.
const editsSafely = (exchange: ExchangeLike): boolean =>
  Boolean(exchange.updateOrder) && exchange.name !== 'bingx' && !hasOnlySizedMarketStops(exchange);

const isLive = (order: Order): boolean => order.status !== OrderStatus.Closed && order.status !== OrderStatus.Canceled;
const ordersOf = (exchange: ExchangeLike): Order[] => exchange.store?.orders ?? [];
const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));
const sameSize = (a: number, b: number): boolean => Math.abs(a - b) <= Math.max(a, b) * 1e-9;
export const named = (stops: readonly Order[]): string => stops.map((stop) => `${stop.price} (${stop.id})`).join(', ');

/** Undefined when `request` has not answered by `deadline`: the engine lets a read take minutes. */
const answered = <T>(request: Promise<T>, deadline: number): Promise<T | undefined> =>
  new Promise((resolve, reject) => {
    const timer = setTimeout(() => resolve(undefined), Math.max(0, deadline - performance.now()));
    void request.then(resolve, reject).finally(() => clearTimeout(timer));
  });

/** The position's own live stops. One attached to an entry that is still open protects that entry's fill, so it stays. */
export const positionStops = (exchange: ExchangeLike, symbol: string, side: Order['side']): Order[] => {
  const live = ordersOf(exchange).filter(isLive);
  return live.filter(
    (order) =>
      order.symbol === symbol &&
      order.side === side &&
      order.type === OrderType.StopLoss &&
      !attachedLegEntry(order, live),
  );
};

const positionOpen = (exchange: ExchangeLike, { symbol, side }: PlaceOrderOpts): boolean => {
  const closes = side === OrderSide.Sell ? PositionSide.Long : PositionSide.Short;
  return (exchange.store?.positions ?? []).some(
    (position) => position.symbol === symbol && position.side === closes && position.contracts !== 0,
  );
};

/**
 * The position is flat in the exchange's current list. A stored row can drop out while the store reloads, so where the
 * exchange can be asked, only a read issued now counts; elsewhere the engine must have proved its list complete, as for nuke.
 */
const positionClosed = async (exchange: ExchangeLike, order: PlaceOrderOpts): Promise<boolean> => {
  if (positionOpen(exchange, order)) return false;
  if (!hasFreshPositionsRead(exchange)) return exchange.store?.loaded?.positionsComplete === true;
  try {
    const read = await answered(exchange.readPositions!(), performance.now() + LISTED_WAIT_MS);
    exchange.syncAccountState?.();
    return read !== undefined && !read.skipped.includes(order.symbol) && !positionOpen(exchange, order);
  } catch {
    return false;
  }
};

const until = async (exchange: ExchangeLike, deadline: number, done: () => boolean): Promise<boolean> => {
  for (;;) {
    exchange.syncAccountState?.();
    if (done()) return true;
    if (exchange.isDisposed || performance.now() >= deadline) return false;
    await sleep(LISTED_POLL_MS);
  }
};

/**
 * Has the exchange list the symbol's open orders again. The engine can add an order when it is accepted, before the
 * exchange lists it (Bybit, MEXC), so a stored row proves nothing until a read sent after it has replaced the rows.
 * `unsupported`: this exchange's reads can't be matched to the request (Bitunix, KuCoin, MEXC, WOO).
 */
const readOpenOrders = async (
  exchange: ExchangeLike,
  symbol: string,
  deadline: number,
): Promise<'read' | 'unsupported' | 'late'> => {
  if (!exchange.requestOrdersRead || !exchange.store?.hasOrdersReadCover) return 'unsupported';
  let token: string | undefined;
  while (token === undefined) {
    try {
      token = await answered(exchange.requestOrdersRead([symbol]), deadline);
      if (token === undefined) return 'late';
    } catch (error) {
      if ((error as SerializedCommandError).kind === 'unsupported') return 'unsupported';
      if (exchange.isDisposed || performance.now() >= deadline) return 'late';
      await sleep(LISTED_POLL_MS);
    }
  }
  const covers = () => exchange.store?.hasOrdersReadCover?.(symbol, token) ?? false;
  return (await until(exchange, deadline, covers)) ? 'read' : 'late';
};

/** `proven` when a read of the exchange's own open orders showed it, not only the engine's copy. */
export type Listed = { order: Order; proven: boolean };

/** A stop with a limit price can miss a fast move, so it doesn't cover the position. OKX lists -1 for none. */
const covers = (order: Order, size: number): boolean =>
  !(Number(order.extra?.conditionalOrderPrice) > 0) &&
  (order.amount === 0 || order.amount > size || sameSize(order.amount, size));

/**
 * Call before sending `order`, for a position of `size`; `edited` is the order it changes. The returned wait takes
 * the ids the exchange answered with and finds the order as the exchange lists it: `closed` when the position is
 * gone, undefined when neither is confirmed in time.
 */
export const watchForListing = (exchange: ExchangeLike, order: PlaceOrderOpts, size: number, edited?: Order) => {
  const tick = exchange.store?.markets?.find((market) => market.symbol === order.symbol)?.precision?.price ?? 0;
  const alike = () =>
    ordersOf(exchange).filter(
      (row) =>
        row.status === OrderStatus.Open &&
        row.symbol === order.symbol &&
        row.side === order.side &&
        row.type === order.type &&
        Math.abs(row.price - order.price!) <= tick / 2 &&
        covers(row, size),
    );
  const before = new Set(ordersOf(exchange).map(({ id }) => id));
  if (edited) before.delete(edited.id);

  return async (ids: readonly string[]): Promise<Listed | 'closed' | undefined> => {
    const deadline = performance.now() + LISTED_WAIT_MS;
    const find = (): Order | undefined => {
      const rows = alike();
      // OKX lists a stop as `<id>_sl`.
      if (ids.length) return rows.find((row) => ids.some((id) => row.id === id || row.id.startsWith(`${id}_`)));
      // Bybit answers a whole-position stop without an id. Only a sure match counts: the old stops go on its word.
      const live = ordersOf(exchange).filter(isLive);
      const own = rows.filter(
        (row) =>
          !before.has(row.id) && !attachedLegEntry(row, live) && (row.amount === 0 || sameSize(row.amount, size)),
      );
      return own.length === 1 ? own[0] : undefined;
    };
    for (;;) {
      const read = await readOpenOrders(exchange, order.symbol, deadline);
      if (read === 'unsupported')
        await until(exchange, deadline, () => Boolean(find()) || !positionOpen(exchange, order));
      const listed = find();
      if (listed && read !== 'late') return { order: listed, proven: read === 'read' };
      if (await positionClosed(exchange, order)) return 'closed';
      if (exchange.isDisposed || performance.now() >= deadline) return undefined;
      await sleep(READ_AGAIN_MS);
    }
  };
};

export const failed = (message: string, cause: unknown, outcome?: CommandOutcome): Error =>
  Object.assign(new Error(message), cause, outcome && { outcome });

/**
 * Moves a position's stop to `target` without cancelling anything first.
 *
 * A stop that covers the position is edited: many exchanges hold one such stop and refuse or replace a second. The
 * engine edits in place, or cancels and places again; when it can't put the old stop back it says so, and so does the
 * error here. Otherwise the new stop goes first, and the old ones are cancelled only once the exchange's own open
 * orders show it. Throws unless the new stop is listed or the position has closed meanwhile.
 * `accepted`: listed only in the engine's own copy, as this exchange's reads can't be matched. `already`: nothing sent.
 */
export const moveStop = async (
  exchange: ExchangeLike,
  target: PlaceOrderOpts,
  existing: readonly Order[],
  size: number,
): Promise<'moved' | 'accepted' | 'already' | 'closed'> => {
  const { symbol, price } = target;
  const covering = existing.filter((stop) => covers(stop, size));
  const inPlace = covering.find((stop) => stop.price === price);
  const edited =
    !inPlace && editsSafely(exchange) ? (covering.find((stop) => stop.amount === 0) ?? covering[0]) : undefined;

  const waitForListing = watchForListing(exchange, target, size, edited);
  let ids = inPlace ? [inPlace.id] : [];
  if (!inPlace) {
    try {
      ids = edited
        ? await exchange.updateOrder!({ order: edited, update: { price: price! } })
        : await exchange.placeOrder!(target);
    } catch (error) {
      throw await refusedMove(exchange, target, error, Boolean(edited));
    }
  }

  const listed = await waitForListing(ids);
  if (listed === 'closed') return 'closed';
  if (!listed) {
    const left = positionStops(exchange, symbol, target.side);
    throw failed(
      left.length
        ? `${symbol}: the exchange took the stop at ${price} but hasn't confirmed it among its open orders. Stops last seen: ${named(left)}. Check your open orders`
        : `${symbol}: the exchange took the stop at ${price} but lists no stop, so the position may be unprotected. Check your open orders and positions`,
      undefined,
      'unknown',
    );
  }

  // The edited stop may still be listed for a moment under its old id. The engine has already replaced it.
  const replaced = new Set(existing.map((stop) => stop.id).filter((id) => id !== edited?.id));
  const extras = positionStops(exchange, symbol, target.side).filter(
    (stop) => stop.id !== listed.order.id && replaced.has(stop.id),
  );
  const moved = inPlace ? 'already' : listed.proven ? 'moved' : 'accepted';
  if (extras.length === 0) return moved;
  if (!listed.proven) {
    throw failed(
      `${symbol}: the exchange took the new stop at ${price}, but the CLI can't re-read its open orders to confirm that, so your old stops stay: ${named(extras)}. Check your open orders, then cancel the old stops`,
      undefined,
      'unknown',
    );
  }
  try {
    if (!exchange.cancelOrders) throw new Error('This exchange connection cannot cancel orders');
    await exchange.cancelOrders(extras);
  } catch (error) {
    const ids = new Set(extras.map((stop) => stop.id));
    const open = positionStops(exchange, symbol, target.side).filter((stop) => ids.has(stop.id));
    throw failed(
      `${symbol}: the new stop at ${price} is in place, but old stops may still be open${open.length ? `: ${named(open)}` : ''}. ${messageOf(error)}`,
      error,
      'unknown',
    );
  }
  return moved;
};

const messageOf = (error: unknown): string => (error instanceof Error ? error.message : String(error));

/** Says what protects the position after a refused or unanswered move, from the exchange's own list where it can. */
const refusedMove = async (
  exchange: ExchangeLike,
  target: PlaceOrderOpts,
  error: unknown,
  edited: boolean,
): Promise<Error> => {
  const { outcome, protection } = error as SerializedCommandError;
  const { symbol, price } = target;
  // Nothing sent, or a new stop refused, leaves the old stops alone. Any other end may not.
  const untouched = outcome === 'notSent' || (outcome === 'rejected' && !edited);
  const read = untouched || (await readOpenOrders(exchange, symbol, performance.now() + LISTED_WAIT_MS)) === 'read';
  const left = positionStops(exchange, symbol, target.side);
  const why = messageOf(error);
  const now = left.length
    ? `${read ? 'Stops the exchange lists now' : 'Stops last seen, not confirmed'}: ${named(left)}`
    : 'No stop is listed, so the position may be unprotected';
  if (protection === 'unprotected') {
    return failed(
      `${symbol}: the stop was not moved to ${price}, and your old stop may be gone, so the position may be unprotected. ${now}. Check your position now: ${why}`,
      error,
    );
  }
  if (outcome !== 'notSent' && outcome !== 'rejected') {
    return failed(
      `${symbol}: moving the stop to ${price} was not confirmed. ${now}. Check your open orders: ${why}`,
      error,
    );
  }
  if (left.length === 0) {
    const none = edited ? now : 'The position has no stop loss';
    return failed(`${symbol}: the stop at ${price} was refused. ${none}: ${why}`, error);
  }
  if (!read)
    return failed(`${symbol}: the stop was not moved to ${price}. ${now}. Check your open orders: ${why}`, error);
  const kept = protection === 'restored' ? 'Your old stop was put back' : 'Your stop is unchanged';
  return failed(`${symbol}: the stop was not moved to ${price}. ${kept}: ${named(left)}. ${why}`, error);
};

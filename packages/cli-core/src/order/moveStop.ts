import type { ExchangeLike } from '../types';
import type { CommandOutcome, SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';
import type { Order, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';

import { OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { attachedLegEntry } from '@tealstreet/script-api-core/src/order/attachedLegs';

/** How long an accepted stop may take to appear among the open orders, as in auto stop loss (TEAL-1087). */
const LISTED_WAIT_MS = 10_000;
const LISTED_POLL_MS = 100;

// BingX edits a stop by cancelling it, and never puts it back when the replacement fails (#3828).
const editsSafely = (exchange: ExchangeLike): boolean => Boolean(exchange.updateOrder) && exchange.name !== 'bingx';

const isLive = (order: Order): boolean => order.status !== OrderStatus.Closed && order.status !== OrderStatus.Canceled;
const ordersOf = (exchange: ExchangeLike): Order[] => exchange.store?.orders ?? [];
const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));
const named = (stops: readonly Order[]): string => stops.map((stop) => `${stop.price} (${stop.id})`).join(', ');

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

/** The accepted order as the exchange lists it; `closed` when the position is gone, undefined when it never appears. */
export const waitUntilListed = async (
  exchange: ExchangeLike,
  order: PlaceOrderOpts,
  covers: (order: Order) => boolean,
): Promise<Order | 'closed' | undefined> => {
  const tick = exchange.store?.markets?.find((market) => market.symbol === order.symbol)?.precision?.price ?? 0;
  const deadline = performance.now() + LISTED_WAIT_MS;
  for (;;) {
    const listed = ordersOf(exchange).find(
      (row) =>
        row.status === OrderStatus.Open &&
        row.symbol === order.symbol &&
        row.side === order.side &&
        row.type === order.type &&
        Math.abs(row.price - order.price!) <= tick / 2 &&
        covers(row),
    );
    if (listed) return listed;
    if (!positionOpen(exchange, order)) return 'closed';
    if (exchange.isDisposed || performance.now() >= deadline) return undefined;
    await sleep(LISTED_POLL_MS);
  }
};

const failed = (message: string, cause: unknown, outcome?: CommandOutcome): Error =>
  Object.assign(new Error(message), cause, outcome && { outcome });

/**
 * Moves a position's stop to `target` without leaving the position bare.
 *
 * A stop that covers the position is edited: many exchanges hold one such stop and refuse or replace a second. The
 * engine edits in place, or puts the old stop back when the new one is refused. Otherwise the new stop goes first and
 * the old ones are cancelled only once the exchange lists it. Throws unless the new stop is listed or the position
 * has closed meanwhile.
 */
export const moveStop = async (
  exchange: ExchangeLike,
  target: PlaceOrderOpts,
  existing: readonly Order[],
  covers: (order: Order) => boolean,
): Promise<'moved' | 'closed'> => {
  const { symbol, price } = target;
  const covering = existing.filter(covers);
  const edited = editsSafely(exchange) ? (covering.find((stop) => stop.amount === 0) ?? covering[0]) : undefined;

  if (!covering.some((stop) => stop.price === price)) {
    try {
      if (edited) await exchange.updateOrder!({ order: edited, update: { price: price! } });
      else await exchange.placeOrder!(target);
    } catch (error) {
      throw refusedMove(exchange, target, error, Boolean(edited));
    }
  }

  const listed = await waitUntilListed(exchange, target, covers);
  if (listed === 'closed') return 'closed';
  if (!listed) {
    const left = positionStops(exchange, symbol, target.side);
    throw failed(
      left.length
        ? `${symbol}: the exchange took the stop at ${price} but doesn't list it yet. Stops listed now: ${named(left)}. Check your open orders`
        : `${symbol}: the exchange took the stop at ${price} but lists no stop, so the position may be unprotected. Check your open orders and positions`,
      undefined,
      'unknown',
    );
  }

  const replaced = new Set(existing.map((stop) => stop.id));
  const extras = positionStops(exchange, symbol, target.side).filter(
    (stop) => stop.id !== listed.id && replaced.has(stop.id),
  );
  if (extras.length === 0) return 'moved';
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
  return 'moved';
};

const messageOf = (error: unknown): string => (error instanceof Error ? error.message : String(error));

/** Says what protects the position after a refused or unanswered move, from the order list and never from hope. */
const refusedMove = (exchange: ExchangeLike, target: PlaceOrderOpts, error: unknown, edited: boolean): Error => {
  const { outcome, protection } = error as SerializedCommandError;
  const { symbol, price } = target;
  const left = positionStops(exchange, symbol, target.side);
  const why = messageOf(error);
  if (protection === 'unprotected' && left.length === 0) {
    return failed(`${symbol}: position unprotected; no stop is in place: ${why}`, error);
  }
  if (outcome !== 'notSent' && outcome !== 'rejected') {
    const now = left.length
      ? `Stops listed now: ${named(left)}`
      : 'No stop is listed, so the position may be unprotected';
    return failed(
      `${symbol}: moving the stop to ${price} was not confirmed. ${now}. Check your open orders: ${why}`,
      error,
    );
  }
  if (left.length === 0) {
    const now = edited ? 'No stop is listed, so the position may be unprotected' : 'The position has no stop loss';
    return failed(`${symbol}: the stop at ${price} was refused. ${now}: ${why}`, error);
  }
  const kept = protection === 'restored' ? 'Your old stop was put back' : 'Your stop is unchanged';
  return failed(`${symbol}: the stop was not moved to ${price}. ${kept}: ${named(left)}. ${why}`, error);
};

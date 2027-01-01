import type { Exchange } from '@tealstreet/safe-cex/src/exchanges/base';
import type { Order, OrderSide, Position } from '@tealstreet/safe-cex/src/types';

import { isBitgetVirtualAttachedTpSlOrder } from '@tealstreet/safe-cex/src/exchanges/bitget/bitget.family';
import {
  OrderSide as OrderSides,
  OrderStatus,
  OrderStopScope,
  OrderType,
  PositionMode,
  PositionSide,
} from '@tealstreet/safe-cex/src/types';
import { isStopLikeOrderType } from './orderPricing';

/**
 * Bybit reports an entry's attached stop or take profit as its own row (`<entry>__stop_loss`), cloned from the
 * entry: not reduce-only, the same amount, the other side, `parentId` naming the entry (TEAL-563/564).
 *
 * `parentId` alone does not make a leg: Coinbase sets it to the client id on every order, Orderly to the group's
 * id on every algo order, and WOO set a lone stop's own id until TEAL-936. A leg is a stop or take profit, neither reduce-only nor close, the same size as its
 * entry, whose entry is in the same list on the same symbol and the other side. The web host's `enforcedRiskAttachedLegs.ts` reads legs by
 * this same rule; keep the two in step.
 */
const LEG_TYPES = new Set<string>([OrderType.StopLoss, OrderType.TakeProfit]);

const isChildRow = (order: Order) => order.parentId !== undefined && order.parentId !== order.id;

/**
 * Attached to another order, so not the position's own stop. A venue can name a group as the parent of a stop that
 * stands alone, and marks that stop (Orderly, TEAL-936). Whether a stop protects anything still counts any parent.
 */
export const isAttachedOrder = (order: Order): boolean =>
  order.parentId !== undefined && order.extra?.stopScope !== OrderStopScope.Standalone;

/** The entry `order` is attached to in `orders`, or undefined when it is not an attached leg there. */
export const attachedLegEntry = <T extends Order>(order: Order, orders: readonly T[]): T | undefined => {
  if (!isChildRow(order) || order.reduceOnly || order.close === true || !LEG_TYPES.has(order.type)) return undefined;
  const entry = orders.find((row) => row.id === order.parentId);
  if (!entry || isChildRow(entry) || entry.symbol !== order.symbol || entry.side === order.side) return undefined;
  return Math.abs(order.amount - entry.amount) <= Math.max(order.amount, entry.amount) * 1e-9 ? entry : undefined;
};

/** The stop loss attached to `entry` in `orders`, or undefined when it carries none. */
export const attachedStopLegOf = <T extends Order>(entry: Order, orders: readonly T[]): T | undefined =>
  orders.find((row) => row.type === OrderType.StopLoss && attachedLegEntry(row, orders)?.id === entry.id);

/**
 * Whether `id` names `row`, also as it was listed before: Bitget lists a stop that shares its order with a take profit as
 * `<order>__stop_loss`, and as `<order>` once that take profit is gone (TEAL-1540); a take profit likewise.
 */
export const namesOrder = (id: string, row: Pick<Order, 'id' | 'type'>): boolean =>
  row.id === id ||
  (row.type === OrderType.StopLoss && id === `${row.id}__stop_loss`) ||
  (row.type === OrderType.TakeProfit && id === `${row.id}__take_profit`);

const RESTING_ENTRY_STATUSES = new Set<string>([OrderStatus.Open, OrderStatus.Creating, OrderStatus.Updating]);
const WAITING_ENTRY_STATUSES = new Set<string>([...RESTING_ENTRY_STATUSES, OrderStatus.Canceling]);

/** Bitunix (`<entry>__sl`) and KuCoin (`<entry>__stop_loss`) name a leg's entry only in the leg's id. */
const entryIdOf = (order: Order): string | undefined => {
  if (isChildRow(order)) return order.parentId;
  const end = order.id.lastIndexOf('__');
  return end > 0 ? order.id.slice(0, end) : undefined;
};

const isLegOfEntry = (order: Order, orders: readonly Order[], statuses: ReadonlySet<string>): boolean => {
  if (!LEG_TYPES.has(order.type)) return false;
  const entryId = entryIdOf(order);
  if (entryId === undefined) return false;
  const entryCopy = order.id === `${entryId}__stop_loss` || order.id === `${entryId}__take_profit`;
  if (!order.reduceOnly && !entryCopy) return false;
  const entry = orders.find((row) => row.id === entryId);
  return (
    entry !== undefined &&
    !isChildRow(entry) &&
    statuses.has(entry.status) &&
    entry.symbol === order.symbol &&
    entry.side !== order.side &&
    !entry.reduceOnly &&
    entry.close !== true
  );
};

/**
 * The stop or take profit of an entry still waiting in `orders`: it protects that entry, not the open position, so
 * replacing the position's stop must leave it (TEAL-1183). A venue's own child order that is not reduce-only may
 * already guard a partly filled entry, so only the SDK's copy of the entry's fields stays without that flag. The Rust
 * exec's `resting_entry_leg` follows this same rule.
 */
export const isRestingEntryLeg = (order: Order, orders: readonly Order[]): boolean =>
  isLegOfEntry(order, orders, RESTING_ENTRY_STATUSES);

/**
 * The same, and of an entry whose cancel is unanswered too: it may still fill. Never the open position's own stop, which
 * a venue marks standalone though it still names a just-filled entry the list has not dropped yet (BloFin).
 */
export const isWaitingEntryLeg = (order: Order, orders: readonly Order[]): boolean =>
  order.extra?.stopScope !== OrderStopScope.Standalone && isLegOfEntry(order, orders, WAITING_ENTRY_STATUSES);

/** The entry still waiting in `orders` that the stop or take profit `order` is attached to, by either rule above. */
export const waitingEntryOf = <T extends Order>(order: Order, orders: readonly T[]): T | undefined => {
  if (!LEG_TYPES.has(order.type) || order.extra?.stopScope === OrderStopScope.Standalone) return undefined;
  const waiting = orders.filter((row) => WAITING_ENTRY_STATUSES.has(row.status));
  return (
    attachedLegEntry(order, waiting) ??
    (isWaitingEntryLeg(order, waiting) ? waiting.find((row) => row.id === entryIdOf(order)) : undefined)
  );
};

export interface SideCancelScope {
  readonly symbol?: string;
  readonly side?: `${OrderSide}`;
  readonly reduceOnly?: boolean;
}

export interface SideCancelOptions<T extends Order> {
  /** Narrows what may be cancelled, such as to the rows a filtered list shows. `orders` itself stays the whole list. */
  readonly among?: (order: T) => boolean;
  /**
   * Only for a list or command of stops alone: the attached ones are then what was asked for, so they go too. Needs the
   * exchange's name, because on Bitget cancelling such a row cancels the waiting entry; there it stays all the same.
   */
  readonly takeAttached?: { readonly exchange: string | undefined };
}

/**
 * The orders a cancel by side or by reduce-only takes, for every host: `cancelled` is what to send, and its length the
 * number to show. `orders` is ONE account's whole list. A waiting short's stop is a buy row of its own, so "cancel buys"
 * would take it and leave the short; the stop and take profit of an entry that stays are `kept` instead (TEAL-1576).
 * A scope with neither side nor reduce-only keeps nothing. Never for a list of ids, which means exactly those orders.
 */
export const ordersCancelledBySide = <T extends Order>(
  orders: readonly T[],
  { symbol, side, reduceOnly }: SideCancelScope,
  { among = () => true, takeAttached }: SideCancelOptions<T> = {},
): { readonly cancelled: T[]; readonly kept: T[] } => {
  const matching = orders.filter(
    (order) =>
      (symbol === undefined || order.symbol === symbol) &&
      (side === undefined || order.side === side) &&
      (reduceOnly === undefined || Boolean(order.reduceOnly) === Boolean(reduceOnly)) &&
      among(order),
  );
  if (side === undefined && reduceOnly === undefined) return { cancelled: matching, kept: [] };
  const ids = new Set(matching.map(({ id }) => id));
  const stays = (order: T): boolean => {
    if (takeAttached && !isBitgetVirtualAttachedTpSlOrder(order, takeAttached.exchange)) return false;
    const entry = waitingEntryOf(order, orders);
    return entry !== undefined && !ids.has(entry.id);
  };
  const kept = new Set(matching.filter(stays));
  return { cancelled: matching.filter((order) => !kept.has(order)), kept: [...kept] };
};

/**
 * Whether `stop` is the SDK's row for a stop that is part of `entry` itself, not an order of its own (its id is made from
 * the entry's, which it names as its parent), so a new size of the entry is the stop's too. Only while nothing of the
 * entry has filled. What was checked on which exchange: `sdk-rs/algos/enforced-risk/README.md`.
 */
export const followsItsEntry = (stop: Order, entry: Order): boolean =>
  stop.parentId === entry.id && stop.id === `${entry.id}__stop_loss` && entry.filled === 0;

/** The position an order of `closeSide` closes: its own field names it, and a reduce-only or close order has no other. */
const closesThatSide = (order: Order, closeSide: `${OrderSide}`): boolean | undefined => {
  if (order.positionSide)
    return order.positionSide === (closeSide === OrderSides.Sell ? PositionSide.Long : PositionSide.Short);
  return order.reduceOnly || order.close === true ? true : undefined;
};

/**
 * The stops, take profits and other close orders a full close leaves with nothing to protect, by whether they are that
 * position's. In hedge mode a stop on the same order side may instead open the other position (TEAL-1359): most venues'
 * rows don't say, and those are `unknown`. Only with `oneWay`, the market's mode proven, is there no other position.
 */
export const closeOrdersBySide = (
  orders: readonly Order[],
  symbol: string,
  closeSide: `${OrderSide}`,
  oneWay: boolean,
): { readonly own: Order[]; readonly unknown: Order[] } => {
  const own: Order[] = [];
  const unknown: Order[] = [];
  for (const order of orders) {
    if (
      order.symbol !== symbol ||
      order.side !== closeSide ||
      order.status !== OrderStatus.Open ||
      order.type === OrderType.Market ||
      !(isStopLikeOrderType(order.type) || order.reduceOnly || order.close) ||
      isRestingEntryLeg(order, orders)
    )
      continue;
    const closes = closesThatSide(order, closeSide) ?? (oneWay ? true : undefined);
    if (closes === undefined) unknown.push(order);
    else if (closes) own.push(order);
  }
  return { own, unknown };
};

/**
 * Proven one-way: the position's own row says so and nothing says hedged. The account's flag proves nothing alone: it
 * reads false until the venue's mode is read, and some venues set the mode per market.
 */
export const provenOneWay = (
  store: Partial<Pick<Exchange['store'], 'options' | 'positions'>>,
  position: Pick<Position, 'symbol' | 'positionMode'>,
): boolean =>
  position.positionMode === PositionMode.OneWay &&
  store.options?.isHedged !== true &&
  !(store.positions ?? []).some((row) => row.symbol === position.symbol && row.positionMode === PositionMode.Hedged);

/** The same where the caller does not know the position mode: only an order that names another position is left out. */
export const closeOrdersLeftBy = (orders: readonly Order[], symbol: string, closeSide: `${OrderSide}`): Order[] =>
  closeOrdersBySide(orders, symbol, closeSide, true).own;

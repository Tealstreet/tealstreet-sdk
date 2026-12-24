import type { Order } from '@tealstreet/safe-cex/src/types';

import { OrderStopScope, OrderType } from '@tealstreet/safe-cex/src/types';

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

/** The entry `order` names as its parent in `orders`, whatever the two sizes; see `attachedLegEntry` for a leg's. */
export const attachedLegParent = <T extends Order>(order: Order, orders: readonly T[]): T | undefined => {
  if (!isChildRow(order) || order.reduceOnly || order.close === true || !LEG_TYPES.has(order.type)) return undefined;
  const entry = orders.find((row) => row.id === order.parentId);
  if (!entry || isChildRow(entry) || entry.symbol !== order.symbol || entry.side === order.side) return undefined;
  return entry;
};

/** The entry `order` is attached to in `orders`, or undefined when it is not an attached leg there. */
export const attachedLegEntry = <T extends Order>(order: Order, orders: readonly T[]): T | undefined => {
  const entry = attachedLegParent(order, orders);
  if (!entry) return undefined;
  return Math.abs(order.amount - entry.amount) <= Math.max(order.amount, entry.amount) * 1e-9 ? entry : undefined;
};

/** The stop loss attached to `entry` in `orders`, or undefined when it carries none. */
export const attachedStopLegOf = <T extends Order>(entry: Order, orders: readonly T[]): T | undefined =>
  orders.find((row) => row.type === OrderType.StopLoss && attachedLegEntry(row, orders)?.id === entry.id);

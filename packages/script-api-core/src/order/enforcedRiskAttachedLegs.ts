import type { Order } from '@tealstreet/safe-cex/src/types';

import { OrderSide, OrderStatus, OrderType } from '@tealstreet/safe-cex/src/types';
import { isWorkingOpeningOrder } from './enforcedRisk';

/**
 * Bybit reports an entry's attached stop or take profit as its own row (`<entry>__stop_loss`), cloned from the entry:
 * not reduce-only, and the entry's row carries no `stopLoss` (TEAL-563/564). The core read that leg as an opening
 * order on the other side and the entry as stopless. A leg only closes its entry's fill, so a host never counts one
 * as an opening and folds it into its entry's bracket. Lifted from web's `enforcedRiskAttachedLegs.ts` so the CLI
 * host (TEAL-471) reads books the same way; web still carries its own copy until it imports this one.
 *
 * `parentId` alone does not make a leg: Coinbase sets it to the client id on every order, Orderly to the group's
 * id on every algo order, and WOO set a lone stop's own id until TEAL-936. A leg is a stop or take profit, not close, the same size as its
 * entry, whose entry is in the same book on the same symbol and the other side. It is not reduce-only, unless its own
 * id names the entry too, as BloFin lists one (TEAL-1075). Anything else keeps counting as the core reads it.
 */
const LEG_TYPES = new Set<string>([OrderType.StopLoss, OrderType.TakeProfit]);
// the core's WORKING_STOP: a leg being cancelled protects nothing, so it gives its entry no level
const WORKING_LEG = new Set<string>([OrderStatus.Open, OrderStatus.Creating, OrderStatus.Updating]);

const isChildRow = (order: Order) => order.parentId !== undefined && order.parentId !== order.id;

const namesItsEntry = ({ id, parentId }: Order) => id === `${parentId}__stop_loss` || id === `${parentId}__take_profit`;

/** The entry `order` is attached to in `orders`, or undefined when it is not an attached leg there. */
export const attachedLegEntry = <T extends Order>(order: Order, orders: readonly T[]): T | undefined => {
  if (!isChildRow(order) || order.close === true || !LEG_TYPES.has(order.type)) return undefined;
  if (order.reduceOnly && !namesItsEntry(order)) return undefined;
  const entry = orders.find((row) => row.id === order.parentId);
  if (!entry || isChildRow(entry) || entry.symbol !== order.symbol || entry.side === order.side) return undefined;
  return Math.abs(order.amount - entry.amount) <= Math.max(order.amount, entry.amount) * 1e-9 ? entry : undefined;
};

/** The core's working opening order, never an entry's attached leg. Host code uses this, not the core's predicate. */
export const isWorkingOpeningRow = (order: Order, side: OrderSide, orders: readonly Order[]): boolean =>
  attachedLegEntry(order, orders) === undefined && isWorkingOpeningOrder(order, side);

const knownLevel = (value: number | undefined) => typeof value === 'number' && Number.isFinite(value) && value > 0;

/**
 * Each attached leg removed and its trigger given to its entry as `stopLoss` / `takeProfit`. An entry that reports its
 * own stop keeps the farther of the two, its own take profit as is. A leg whose entry is not in the list stays. A leg
 * that is not working (being cancelled) is still removed, since it never opens anything, but gives its entry no level.
 */
export const foldAttachedLegs = <T extends Order>(orders: readonly T[]): readonly T[] => {
  const levels = new Map<string, { stopLoss?: number; takeProfit?: number }>();
  const legs = new Set<T>();
  for (const leg of orders) {
    const entry = attachedLegEntry(leg, orders);
    if (!entry) continue;
    legs.add(leg);
    if (!WORKING_LEG.has(leg.status) || !knownLevel(leg.price)) continue;
    const level = levels.get(entry.id) ?? {};
    const farther = entry.side === OrderSide.Buy ? Math.min : Math.max;
    if (leg.type === OrderType.StopLoss)
      level.stopLoss = level.stopLoss === undefined ? leg.price : farther(level.stopLoss, leg.price);
    else level.takeProfit = leg.price;
    levels.set(entry.id, level);
  }
  if (legs.size === 0) return orders;
  return orders
    .filter((order) => !legs.has(order))
    .map((order) => {
      const level = levels.get(order.id);
      if (!level) return order;
      // only known levels are written: a present but undefined `stopLoss` tells the core the entry has no stop
      const patch: { stopLoss?: number; takeProfit?: number } = {};
      if (level.stopLoss !== undefined) {
        const own = order.stopLoss;
        const farther = order.side === OrderSide.Buy ? Math.min : Math.max;
        const stop = knownLevel(own) ? farther(own as number, level.stopLoss) : level.stopLoss;
        if (stop !== own) patch.stopLoss = stop;
      }
      if (level.takeProfit !== undefined && !knownLevel(order.takeProfit)) patch.takeProfit = level.takeProfit;
      return Object.keys(patch).length === 0 ? order : { ...order, ...patch };
    });
};

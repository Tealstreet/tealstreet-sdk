import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, OrderStopScope, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideEnforcedRisk, decideStopEdit, readEnforcedRiskBudget } from './enforcedRisk';
import { enforcedRiskBook, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';

/**
 * TEAL-1404: a waiting entry's own stop, in each exchange's shape, counts for that entry alone. Held 0.003 at 60,000, an
 * entry for 0.003 at 59,900 with its stop at 59,700 (mirrored for a short).
 */
describe.each([PositionSide.Long, PositionSide.Short])('a waiting entry’s stop beside an open %s', (side) => {
  const isLong = side === PositionSide.Long;
  const at = (price: number) => (isLong ? price : 120_000 - price);
  const entry = (over: Partial<Order> = {}) =>
    limitEntry(side, at(59_900), 0.003, { id: 'e', stopLoss: at(59_700), ...over });
  const leg = (over: Partial<Order> = {}) =>
    stopOrder(side, at(59_700), 0.003, { id: 'e__stop_loss', parentId: 'e', ...over });
  const shapes: [string, Order[]][] = [
    ['BloFin', [entry(), leg()]],
    ['Bitrue', [entry(), leg({ id: 'child' })]],
    ['KuCoin', [entry(), leg({ parentId: undefined })]],
    ['Bitunix', [entry(), leg({ id: 'e__sl', parentId: undefined })]],
    ['Phemex', [entry(), leg({ reduceOnly: false, amount: 0 })]],
    ['an entry being cancelled', [entry({ status: OrderStatus.Canceling }), leg()]],
  ];
  const book = (orders: Order[], open = true) =>
    enforcedRiskBook({
      orders,
      positions: open ? [openPosition(side, 0.003, 60_000)] : [],
      referencePrice: at(60_100),
      maxLoss: { kind: 'amount', value: 6.2 },
    });
  const loss = (orders: Order[], open = true) => readEnforcedRiskBudget(book(orders, open), side)?.committedLoss;
  const whole = stopOrder(side, at(59_500), 0, { id: 'own' });

  it.each(shapes)('counts for its own order alone (%s)', (_name, orders) => {
    expect(loss(orders)).toBe(Infinity);
    const add = {
      side: isLong ? OrderSide.Buy : OrderSide.Sell,
      legs: [{ price: at(60_100), nativeSize: 0.001, marketFilled: true }],
    };
    expect(decideEnforcedRisk(book(orders), add)).toMatchObject({ kind: 'refuse', reason: 'noStop' });
  });

  it.each(shapes)('changes nothing for its entry, nor beside the position’s own stop (%s)', (_name, orders) => {
    expect(loss(orders, false)).toBeCloseTo(loss([entry()], false) as number, 9);
    expect(loss([...orders, whole])).toBeCloseTo(loss([entry(), whole]) as number, 9);
  });

  it('counts a filled entry’s stop, which is the position’s by then', () => {
    const own = leg({ id: 't__stop_loss', extra: { stopScope: OrderStopScope.Standalone } });
    expect(loss([own])).toBeLessThan(6.2);
  });

  it.each(shapes)('can still be moved nearer by hand (%s)', (_name, orders) => {
    const edit = { orderId: orders[1].id, fromPrice: at(59_700), toPrice: at(59_750) };
    expect(decideStopEdit(book(orders, false), side, edit, 'refuse').kind).toBe('allow');
  });
});

import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, OrderStopScope, OrderType } from '@tealstreet/safe-cex/src/types';
import { attachedLegEntry, attachedLegParent, attachedStopLegOf, isAttachedOrder } from './attachedLegs';

const order = (overrides: Partial<Order>): Order =>
  ({
    id: 'entry',
    status: OrderStatus.Open,
    symbol: 'BTCUSDT',
    type: OrderType.Limit,
    side: OrderSide.Buy,
    price: 48_395,
    amount: 0.001,
    filled: 0,
    remaining: 0.001,
    reduceOnly: false,
    ...overrides,
  }) as Order;

describe.each([
  { side: OrderSide.Buy, legSide: OrderSide.Sell, stop: 47_500 },
  { side: OrderSide.Sell, legSide: OrderSide.Buy, stop: 49_300 },
])('a $side entry', ({ side, legSide, stop }) => {
  const entry = order({ side });
  const leg = order({
    id: 'entry__stop_loss',
    parentId: 'entry',
    type: OrderType.StopLoss,
    side: legSide,
    price: stop,
  });
  const takeProfit = { ...leg, id: 'entry__take_profit', type: OrderType.TakeProfit };

  it('finds its attached stop and maps the stop back to it', () => {
    expect(attachedStopLegOf(entry, [entry, takeProfit, leg])).toBe(leg);
    expect(attachedLegEntry(leg, [entry, leg])).toBe(entry);
  });

  it('has none when only a take profit, a reduce-only stop or a differently sized stop is attached', () => {
    expect(attachedStopLegOf(entry, [entry, takeProfit])).toBeUndefined();
    expect(attachedStopLegOf(entry, [entry, { ...leg, reduceOnly: true }])).toBeUndefined();
    expect(attachedStopLegOf(entry, [entry, { ...leg, amount: 0.0005 }])).toBeUndefined();
  });

  it('names the entry of a stop of any size, which is not a leg’s own rule (TEAL-1177)', () => {
    for (const amount of [0.0005, 0.001, 0.002]) {
      expect(attachedLegParent({ ...leg, amount }, [entry, leg])).toBe(entry);
    }
    expect(attachedLegEntry({ ...leg, amount: 0.002 }, [entry, leg])).toBeUndefined();
    expect(attachedLegParent({ ...leg, side }, [entry, leg])).toBeUndefined();
    expect(attachedLegParent({ ...leg, reduceOnly: true }, [entry, leg])).toBeUndefined();
  });

  it('ignores a parentId that only names a client id or the row itself', () => {
    expect(attachedStopLegOf(entry, [entry, { ...leg, parentId: 'client-1' }])).toBeUndefined();
    expect(attachedLegEntry({ ...leg, parentId: leg.id }, [entry, leg])).toBeUndefined();
    expect(attachedStopLegOf(entry, [entry, { ...leg, side }])).toBeUndefined();
  });
});

it('reads a stop its venue marks as standalone as not attached, though a group is its parent (TEAL-936)', () => {
  const stop = order({ id: 'leg', type: OrderType.StopLoss, side: OrderSide.Sell });
  expect(isAttachedOrder(stop)).toBe(false);
  expect(isAttachedOrder({ ...stop, parentId: 'group' })).toBe(true);
  expect(isAttachedOrder({ ...stop, parentId: 'group', extra: { stopScope: OrderStopScope.Position } })).toBe(true);
  expect(isAttachedOrder({ ...stop, parentId: 'group', extra: { stopScope: OrderStopScope.Standalone } })).toBe(false);
});

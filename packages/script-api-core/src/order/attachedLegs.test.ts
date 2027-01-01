import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, OrderStopScope, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  attachedLegEntry,
  attachedStopLegOf,
  followsItsEntry,
  isAttachedOrder,
  isRestingEntryLeg,
  isWaitingEntryLeg,
  namesOrder,
  ordersCancelledBySide,
  waitingEntryOf,
} from './attachedLegs';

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

it('knows the half of a pair that stayed by the id it had in the pair, and nothing else by it', () => {
  const stop = { id: '7', type: OrderType.StopLoss };
  const target = { id: '7', type: OrderType.TakeProfit };
  expect([namesOrder('7', stop), namesOrder('7__stop_loss', stop), namesOrder('7__take_profit', target)]).toEqual([
    true,
    true,
    true,
  ]);
  expect([namesOrder('7__take_profit', stop), namesOrder('7__stop_loss', target)]).toEqual([false, false]);
  expect(namesOrder('7__stop_loss', { id: '7', type: OrderType.Limit })).toBe(false);
  expect(namesOrder('7', { id: '7__stop_loss', type: OrderType.StopLoss })).toBe(false);
});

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

describe('isRestingEntryLeg', () => {
  const entry = order({ id: 'e' });
  const leg = order({ id: 'e__sl', type: OrderType.StopLoss, side: OrderSide.Sell, reduceOnly: true });

  it.each([
    ['Bitunix, named only by id', leg],
    ['its take profit', { ...leg, id: 'e__tp', type: OrderType.TakeProfit }],
    ['KuCoin, named only by id', { ...leg, id: 'e__stop_loss' }],
    ["the SDK's copy of the entry", { ...leg, id: 'e__stop_loss', parentId: 'e', reduceOnly: false }],
    ["the venue's own child order", { ...leg, id: 'native', parentId: 'e' }],
  ])('knows %s', (_name, row) => {
    expect(isRestingEntryLeg(row, [entry, row])).toBe(true);
  });

  it.each([
    ['the entry is gone', { id: 'other' }],
    ['the entry has filled', { status: OrderStatus.Closed }],
    ['the entry is on the same side', { side: OrderSide.Sell }],
    ['the entry is on another symbol', { symbol: 'ETHUSDT' }],
    ['the parent only reduces', { reduceOnly: true }],
    ['the parent is itself a child', { parentId: 'group' }],
  ])('is false when %s', (_name, change) => {
    expect(isRestingEntryLeg(leg, [{ ...entry, ...change }, leg])).toBe(false);
  });

  it('of an entry whose cancel is unanswered is told apart: it may still fill', () => {
    const cancelling = { ...entry, status: OrderStatus.Canceling };
    expect(isRestingEntryLeg(leg, [cancelling, leg])).toBe(false);
    expect(isWaitingEntryLeg(leg, [cancelling, leg])).toBe(true);
    expect(isWaitingEntryLeg(leg, [{ ...entry, status: OrderStatus.Closed }, leg])).toBe(false);
    const standalone = { ...leg, extra: { stopScope: OrderStopScope.Standalone } };
    expect(isWaitingEntryLeg(standalone, [entry, standalone])).toBe(false);
  });

  it('follows its entry only as the row the SDK builds from it, and while nothing has filled', () => {
    const own = { ...leg, id: 'e__stop_loss', parentId: 'e' };
    for (const row of [own, { ...own, reduceOnly: false }]) {
      expect(followsItsEntry(row, entry)).toBe(true);
      expect(followsItsEntry(row, { ...entry, filled: 0.0005 })).toBe(false);
    }
    for (const over of [{ parentId: undefined }, { id: 'e__sl' }, { id: 'child' }, { id: 'tpsl__stop_loss' }])
      expect(followsItsEntry({ ...own, ...over }, entry)).toBe(false);
  });

  it('is false for a standalone stop and for a child order that could open a position', () => {
    expect(isRestingEntryLeg({ ...leg, id: 'own' }, [entry])).toBe(false);
    expect(isRestingEntryLeg({ ...leg, id: '__sl' }, [entry])).toBe(false);
    expect(isRestingEntryLeg({ ...leg, id: 'native', parentId: 'e', reduceOnly: false }, [entry])).toBe(false);
  });
});

// TEAL-1576: a waiting short's stop is a buy row of its own
describe.each([
  { side: OrderSide.Sell, legSide: OrderSide.Buy },
  { side: OrderSide.Buy, legSide: OrderSide.Sell },
])('a cancel by side beside a waiting $side entry', ({ side, legSide }) => {
  const entry = order({ id: 'e', side });
  const plain = order({ id: 'plain', side: legSide });
  const copies = [OrderType.StopLoss, OrderType.TakeProfit].map((type) =>
    order({
      id: `e__${type === OrderType.StopLoss ? 'stop_loss' : 'take_profit'}`,
      parentId: 'e',
      type,
      side: legSide,
    }),
  );
  const byIdOnly = copies.map((leg) => ({
    ...leg,
    id: leg.type === OrderType.StopLoss ? 'e__sl' : 'e__tp',
    parentId: undefined,
    reduceOnly: true,
  }));
  const children = copies.map((leg, i) => ({ ...leg, id: `child-${i}`, reduceOnly: true }));
  const sameSize = copies.map((leg, i) => ({ ...leg, id: `child-${i}` }));

  it.each([
    ['rows the SDK copies from the entry', copies],
    ['rows named only by id', byIdOnly],
    ["the venue's own children", children],
    ['children that are not reduce-only', sameSize],
  ])('leaves its stop and take profit: %s', (_name, legs) => {
    const orders = [entry, ...legs, plain];
    expect(ordersCancelledBySide(orders, { side: legSide })).toEqual({ cancelled: [plain], kept: legs });
    expect(legs.map((leg) => waitingEntryOf(leg, orders))).toEqual([entry, entry]);
    // nothing is chosen by side, so the entry goes too
    expect(ordersCancelledBySide(orders, { symbol: 'BTCUSDT' })).toEqual({ cancelled: orders, kept: [] });
  });

  it('takes them with their entry when one reduce-only choice holds both', () => {
    const orders = [entry, ...sameSize, plain];
    expect(ordersCancelledBySide(orders, { reduceOnly: false })).toEqual({ cancelled: orders, kept: [] });
    const asked = [entry, ...children, plain];
    expect(ordersCancelledBySide(asked, { reduceOnly: true })).toEqual({ cancelled: [], kept: children });
  });

  it('finds the entry when the list shows only stops, and takes the attached ones only when asked to', () => {
    const own = order({ id: 'own', type: OrderType.StopLoss, side: legSide, reduceOnly: true });
    const among = (row: Order) => row.type !== OrderType.Limit;
    const scope = { symbol: 'BTCUSDT', side: legSide };
    for (const legs of [copies, byIdOnly, children, sameSize]) {
      const orders = [entry, ...legs, plain, own];
      expect(ordersCancelledBySide(orders, scope, { among })).toEqual({ cancelled: [own], kept: legs });
      const all = { cancelled: [...legs, own], kept: [] };
      expect(ordersCancelledBySide(orders, scope, { among, takeAttached: { exchange: 'bybit' } })).toEqual(all);
    }
  });

  it('never takes a Bitget row whose cancel would cancel the waiting entry', () => {
    const takeAttached = { exchange: 'bitget' };
    const scope = { side: legSide };
    expect(ordersCancelledBySide([entry, ...copies], scope, { takeAttached })).toEqual({ cancelled: [], kept: copies });
    // the entry is gone: the rows are orders of their own now
    expect(ordersCancelledBySide(copies, scope, { takeAttached })).toEqual({ cancelled: copies, kept: [] });
  });

  it('keeps them while the entry has partly filled or its cancel is unanswered, not once it is gone', () => {
    for (const change of [{ filled: 0.0005 }, { status: OrderStatus.Canceling }])
      expect(ordersCancelledBySide([{ ...entry, ...change }, ...copies], { side: legSide }).cancelled).toEqual([]);
    for (const rest of [[], [{ ...entry, status: OrderStatus.Closed }], [{ ...entry, status: OrderStatus.Canceled }]])
      expect(ordersCancelledBySide([...rest, ...copies], { side: legSide }).cancelled).toEqual(copies);
  });

  it("takes an open position's own stop, in one-way and in hedge mode", () => {
    const own = order({ id: 'own', type: OrderType.StopLoss, side: legSide, reduceOnly: true });
    const standalone = { ...own, id: 'e__sl', extra: { stopScope: OrderStopScope.Standalone } };
    const hedged = { ...own, positionSide: side === OrderSide.Sell ? PositionSide.Short : PositionSide.Long };
    // names a waiting entry of its own size, and the venue says it stands alone
    const named = { ...own, reduceOnly: false, parentId: 'e', extra: { stopScope: OrderStopScope.Standalone } };
    for (const stop of [own, standalone, hedged, named])
      expect(ordersCancelledBySide([entry, stop], { side: legSide }).cancelled).toEqual([stop]);
  });
});

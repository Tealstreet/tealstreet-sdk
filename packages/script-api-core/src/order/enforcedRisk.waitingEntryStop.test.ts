import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, OrderStopScope, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideEnforcedRisk, decideOpeningAmend, decideStopEdit, readEnforcedRiskBudget } from './enforcedRisk';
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
  const book = (orders: Order[], open = true, record?: number, max = 6.2) =>
    enforcedRiskBook({
      farthestBrackets: record === undefined ? {} : { [side]: record },
      orders,
      positions: open ? [openPosition(side, 0.003, 60_000)] : [],
      referencePrice: at(60_100),
      maxLoss: { kind: 'amount', value: max },
    });
  const loss = (orders: Order[], open = true, record?: number) =>
    readEnforcedRiskBudget(book(orders, open, record), side)?.committedLoss;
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

  describe('says where its entry’s stop rests', () => {
    const far = leg({ price: at(58_000), parentId: undefined });
    const unread = entry({ stopLoss: undefined });
    const atFar = loss([entry({ stopLoss: at(58_000) }), whole]) as number;

    it('where nothing else does, or the saved record or the entry’s own row has it nearer', () => {
      expect(loss([unread, far, whole])).toBeCloseTo(atFar, 9);
      expect(loss([unread, far, whole], true, at(59_700))).toBeCloseTo(atFar, 9);
      expect(loss([entry(), far, whole])).toBeCloseTo(atFar, 9);
      expect(loss([entry(), leg({ price: at(59_800) }), whole])).toBeCloseTo(loss([entry(), whole]) as number, 9);
    });

    it('but not once it is being cancelled', () => {
      expect(loss([unread, { ...far, status: OrderStatus.Canceling }, whole])).toBeUndefined();
    });

    it('and at both prices while it is being moved', () => {
      const edit = { orderId: far.id, fromPrice: at(58_000), toPrice: at(50_000) };
      const moved = book([unread, far, whole], false, at(59_700));
      expect(decideStopEdit(moved, side, edit, 'refuse').kind).toBe('refuse');
    });
  });

  describe.each(shapes.slice(0, 5))('counts once while it is being edited (%s)', (_name, [waiting, own]) => {
    const farther = { orderId: own.id, fromPrice: at(59_700), toPrice: at(58_500) };
    const held = stopOrder(side, at(58_000), 0, { id: 'own' });

    it('beside the position’s own stop, at the loss both leave', () => {
      // 6 for the position and 4.2 for the entry, before fees; counted as the position's too it would be 1.5 less
      const decide = (max: number, waits = waiting) =>
        decideStopEdit(book([waits, own, held], true, undefined, max), side, farther, 'refuse').kind;
      const unread = { ...waiting, stopLoss: undefined };
      expect([decide(10), decide(10, unread)]).toEqual(['refuse', 'refuse']);
      expect([decide(13), decide(11, unread)]).toEqual(['allow', 'allow']);
    });

    it('and leaves a position without a stop unlimited', () => {
      const open = book([waiting, own], true, undefined, 1_000);
      expect(decideStopEdit(open, side, farther, 'refuse').kind).toBe('refuse');
      const nearer = decideStopEdit(open, side, { ...farther, toPrice: at(59_750) }, 'refuse');
      expect(nearer).toMatchObject({ kind: 'allow', warning: expect.anything() });
    });
  });

  it('with a limit of its own is priced at it, and can still be moved nearer', () => {
    const limited = leg({ extra: { conditionalOrderPrice: at(59_600) } });
    const rows = [entry(), limited, whole];
    expect(loss(rows)).toBeCloseTo(loss([entry({ stopLoss: at(59_600) }), whole]) as number, 9);
    const move = (to: number) =>
      decideStopEdit(
        book(rows, true, undefined, 1_000),
        side,
        { orderId: limited.id, fromPrice: at(59_700), toPrice: at(to) },
        'refuse',
      ).kind;
    expect(move(59_750)).toBe('allow');
    expect(move(59_650)).toBe('allow');
    expect(move(59_550)).toBe('refuse');
  });

  it('is no proof that it follows a bigger size', () => {
    const rows = [entry({ stopLoss: undefined }), leg({ parentId: undefined })];
    const amend = (toNativeSize: number, toPrice = at(59_900)) =>
      decideOpeningAmend(book(rows, false), { orderId: 'e', toPrice, toNativeSize }, 'refuse');
    expect(amend(0.004)).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
    expect(amend(0.002).kind).toBe('allow');
    expect(amend(0.003, at(59_850)).kind).toBe('allow');
  });

  it('counts a filled entry’s stop, which is the position’s by then', () => {
    const own = leg({ id: 't__stop_loss', extra: { stopScope: OrderStopScope.Standalone } });
    expect(loss([own])).toBeLessThan(6.2);
    // still named by an entry the list has not dropped yet
    expect(loss([entry(), own])).toBeLessThan(6.2);
  });

  it.each(shapes)('can still be moved nearer by hand (%s)', (_name, orders) => {
    const edit = { orderId: orders[1].id, fromPrice: at(59_700), toPrice: at(59_750) };
    expect(decideStopEdit(book(orders, false), side, edit, 'refuse').kind).toBe('allow');
  });
});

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
      expect(decideStopEdit(open, side, { ...farther, toPrice: at(59_750) }, 'refuse').kind).toBe('allow');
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

  describe.each([
    ['named by its order too', entry()],
    ['named by its own row alone', entry({ stopLoss: undefined })],
  ])('keeps its own size (%s)', (_name, waiting) => {
    /** An order of its own, as Bitrue lists it. */
    const child = (over: Partial<Order> = {}) => leg({ id: 'child', ...over });
    const amend = (rows: Order[], toNativeSize: number, toPrice = at(59_900)) =>
      decideOpeningAmend(book(rows, false), { orderId: 'e', toPrice, toNativeSize }, 'refuse');
    const bigger = {
      kind: 'refuse',
      reason: 'stopCoversLess',
      message:
        'Order not changed. We can’t confirm that this order’s stop loss would cover the new size. Cancel it and place a new order instead.',
    };

    it('when its order is changed', () => {
      expect(amend([waiting, child()], 0.004)).toMatchObject(bigger);
      expect(amend([waiting, child()], 0.002).kind).toBe('allow');
      expect(amend([waiting, child()], 0.003, at(59_850)).kind).toBe('allow');
      // its row alone does not say what the bigger order's stop is
      const covered = waiting.stopLoss === undefined ? 'refuse' : 'allow';
      expect(amend([waiting, child({ amount: 0.004, remaining: 0.004 })], 0.004).kind).toBe(covered);
      expect(amend([waiting, child({ amount: 0 })], 0.004).kind).toBe(covered);
    });

    it('when it is read', () => {
      const small = child({ amount: 0.002, remaining: 0.002 });
      expect(loss([waiting, small], false)).toBe(Infinity);
      expect(loss([waiting, small, whole])).toBeGreaterThanOrEqual(loss([waiting, child(), whole]) as number);
    });

    it('when it is edited', () => {
      const edit = (rows: Order[], to: number, from: number, size: number) =>
        decideStopEdit(
          book(rows, false, undefined, 5),
          side,
          {
            orderId: rows[1].id,
            fromPrice: at(59_700),
            toPrice: at(to),
            fromNativeSize: from,
            toNativeSize: size,
            reduceOnly: true,
          },
          'refuse',
        );
      const rows = [waiting, child()];
      const less = {
        kind: 'refuse',
        reason: 'stopCoversLess',
        message: expect.stringContaining('The smallest size that works is 0.003.'),
      };
      for (const to of [59_600, 59_700, 59_750]) expect(edit(rows, to, 0.003, 0.002)).toMatchObject(less);
      // what it covers of the order stays or grows
      const small = [waiting, child({ amount: 0.002, remaining: 0.002 })];
      const large = [waiting, child({ amount: 0.005, remaining: 0.005 })];
      for (const to of [59_700, 59_750]) {
        expect(edit(rows, to, 0.003, 0.003).kind).toBe('allow');
        expect(edit(rows, to, 0.003, 0.004).kind).toBe('allow');
        expect(edit(large, to, 0.005, 0.003).kind).toBe('allow');
        expect(edit(small, to, 0.002, 0.002).kind).toBe('allow');
        expect(edit(small, to, 0.002, 0.0025).kind).toBe('allow');
      }
      expect(edit(rows, 59_600, 0.003, 0.004).kind).toBe('allow');
      expect(edit(rows, 57_000, 0.003, 0.004).kind).toBe('refuse');
    });

    it('once its order is partly filled', () => {
      const partly = { ...waiting, filled: 0.001, remaining: 0.002 };
      // listed at what is left, or still at the whole order
      for (const size of [0.002, 0.003]) {
        const rows = [partly, child({ amount: size, remaining: size }), stopOrder(side, at(59_500), 0, { id: 'own' })];
        const on = (max: number) => ({ ...book(rows, true, undefined, max) });
        expect(
          decideOpeningAmend(on(50), { orderId: 'e', toPrice: at(59_900), toNativeSize: 0.0025 }, 'refuse'),
        ).toMatchObject(bigger);
        const move = (to: number, max: number) =>
          decideStopEdit(on(max), side, { orderId: 'child', fromPrice: at(59_700), toPrice: at(to) }, 'refuse').kind;
        expect(move(59_750, 0.5)).toBe('allow');
        expect(move(59_600, 50)).toBe('allow');
        expect(move(57_000, 3)).toBe('refuse');
      }
    });

    it('when an edit changes nothing', () => {
      const same = { orderId: 'child', fromPrice: at(59_700), toPrice: at(59_700) };
      expect(decideStopEdit(book([waiting, child()]), side, same, 'refuse').kind).toBe('allow');
    });
  });

  describe('that is part of its order follows its size', () => {
    const unnamed = entry({ stopLoss: undefined });
    const position = OrderStopScope.Position;
    const rows: [string, Order, Order][] = [
      ['Bybit', entry(), leg({ reduceOnly: false, extra: { stopScope: position } })],
      ['Bitget', entry(), leg({ reduceOnly: false, extra: { remainingNative: 0.003 } })],
      ['ApeX', entry(), leg({ reduceOnly: false })],
      ['BloFin', entry(), leg()],
    ];
    const amend = (orders: Order[], toNativeSize: number, open = false, proven?: true) =>
      decideOpeningAmend(
        book(orders, open, undefined, 10),
        { orderId: 'e', toPrice: at(59_900), toNativeSize, ...(proven && { stopFollowsPartFill: proven }) },
        'refuse',
      );

    it.each(rows)('%s', (_name, waiting, own) => {
      expect(amend([waiting, own], 0.004).kind).toBe('allow');
      // the max loss still decides
      expect(amend([waiting, own], 0.1)).toMatchObject({ kind: 'cap', adjusted: 'size' });
      expect(amend([unnamed, own], 0.004).kind).toBe('refuse');
      // its row still at the old size once the order is bigger
      expect(loss([{ ...waiting, amount: 0.004, remaining: 0.004 }, own], false)).toBeLessThan(2);
      const partly = { ...waiting, filled: 0.001, remaining: 0.002 };
      expect(amend([partly, own, whole], 0.0025, true)).toMatchObject({ kind: 'refuse', reason: 'stopCoversLess' });
      // unless the host knows better; the max loss still decides
      expect(amend([partly, own, whole], 0.0025, true, true).kind).toBe('allow');
      expect(amend([partly, own, whole], 0.1, true, true)).toMatchObject({ kind: 'cap', adjusted: 'size' });
      // another stop of the order, whose size cannot be read
      const unread = leg({ id: 'child', amount: NaN, remaining: NaN });
      for (const stops of [
        [own, unread],
        [unread, own],
      ])
        expect(amend([waiting, ...stops], 0.004)).toMatchObject({ kind: 'refuse', reason: 'stopCoversLess' });
    });

    it('and listed at size 0 covers it too, once partly filled only where the host or the exchange says so', () => {
      const partly = entry({ filled: 0.001, remaining: 0.002 });
      const zero = leg({ reduceOnly: false, amount: 0 });
      expect(amend([entry(), zero], 0.004).kind).toBe('allow');
      expect(amend([partly, zero, whole], 0.0025, true)).toMatchObject({ kind: 'refuse', reason: 'stopCoversLess' });
      expect(amend([partly, zero, whole], 0.0025, true, true).kind).toBe('allow');
      expect(amend([partly, leg({ close: true }), whole], 0.0025, true).kind).toBe('allow');
    });

    it('but not where it is an order of its own', () => {
      const separate = [
        leg({ id: 'child' }),
        leg({ id: 't__stop_loss' }),
        leg({ parentId: undefined }),
        // Weex: part of the order, but not checked on the exchange
        leg({ id: 'e__sl' }),
      ];
      for (const own of separate)
        for (const proven of [undefined, true] as const)
          expect(amend([unnamed, own], 0.004, false, proven)).toMatchObject({
            kind: 'refuse',
            reason: 'stopCoversLess',
          });
    });
  });

  describe('needs the order, its reservation or the saved record too when the order is made bigger', () => {
    const covers = leg({ id: 'child', amount: 0.004, remaining: 0.004 });
    const part = leg({ reduceOnly: false });
    const [silent, names] = [entry({ stopLoss: undefined }), entry()];
    const [nearer, farther] = [at(59_800), at(59_000)];
    const amend = (rows: Order[], reserved: number | null | undefined, record?: number, toPrice = at(59_900)) =>
      decideOpeningAmend(
        {
          ...book(rows, false, record, 2),
          ...(reserved !== undefined && { bracketStopOf: () => reserved }),
        },
        { orderId: 'e', toPrice, toNativeSize: 0.0035 },
        'refuse',
      );

    // [the order's own stop, its reservation, the saved record, a stop row that covers the size, one that is part of the order, BloFin's]
    it.each([
      ['silent', undefined, undefined, 'refuse', 'refuse', 'refuse'],
      ['silent', undefined, nearer, 'allow', 'refuse', 'refuse'],
      ['silent', undefined, farther, 'refuse', 'refuse', 'refuse'],
      ['silent', null, undefined, 'refuse', 'refuse', 'refuse'],
      ['silent', null, nearer, 'refuse', 'refuse', 'refuse'],
      ['silent', null, farther, 'refuse', 'refuse', 'refuse'],
      ['silent', at(59_700), undefined, 'allow', 'allow', 'allow'],
      ['silent', at(59_700), nearer, 'allow', 'allow', 'allow'],
      ['silent', at(59_700), farther, 'allow', 'allow', 'allow'],
      ['names', undefined, undefined, 'allow', 'allow', 'allow'],
      ['names', undefined, farther, 'allow', 'allow', 'allow'],
      ['names', null, undefined, 'refuse', 'refuse', 'refuse'],
      ['names', at(59_700), farther, 'allow', 'allow', 'allow'],
    ] as const)('order %s, reservation %s, record %s', (own, reserved, record, whole, following, blofin) => {
      const waiting = own === 'names' ? names : silent;
      const decided = [covers, part, leg()].map((row) => amend([waiting, row], reserved, record).kind);
      expect(decided).toEqual([whole, following, blofin]);
    });

    const unconfirmed = {
      kind: 'refuse',
      reason: 'stopCoversLess',
      messageInfo: { params: { why: { kind: 'openingAmendStopSize' } } },
    };

    it.each([undefined, farther])('and says that its stop is not confirmed (record %s)', (record) => {
      for (const row of [covers, part, leg()])
        expect(amend([silent, row], undefined, record)).toMatchObject(unconfirmed);
    });

    it('but names another order whose stop is the one not known', () => {
      const other = entry({ id: 'o', stopLoss: undefined });
      const its = leg({ id: 'other', parentId: 'o', amount: 0.004, remaining: 0.004 });
      const refused = amend([names, covers, other, its], undefined);
      expect(refused).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
      expect(refused).toMatchObject({ unknownBracketEntries: [{ orderId: 'o' }] });
    });

    it('and counts the farther of the record and the stop row', () => {
      const allowed = (row: Order, record: number) => amend([silent, row], undefined, record).kind === 'allow';
      const farRow = leg({ id: 'child', amount: 0.004, remaining: 0.004, price: farther });
      expect([allowed(covers, nearer), allowed(covers, farther), allowed(farRow, nearer)]).toEqual([
        true,
        false,
        false,
      ]);
    });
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

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideEntryStopAmend, decideStopEdit, enforceOpeningRisk, readEnforcedRiskBudget } from './enforcedRisk';
import {
  enforcedRiskBook,
  limitBuy,
  limitEntry,
  LINEAR_BTCUSDT,
  marketBuy,
  openPosition,
  stopOrder,
} from './enforcedRisk.fixtures';
import { absorbFills, NO_RESERVATIONS, recordFill, reserveSend } from './enforcedRiskReservations';

describe('actionable risk advice', () => {
  it('waits for a market rider fill instead of blaming a resting entry', () => {
    const outcome = enforceOpeningRisk(
      enforcedRiskBook({
        plannedStops: { long: 59_000 },
        extraEntries: [
          { side: OrderSide.Buy, price: 60_000, nativeSize: 0.01, marketFilled: true, filled: true, stop: null },
        ],
      }),
      marketBuy(60_000, 0.001),
      'refuse',
    );
    expect(outcome).toMatchObject({
      send: false,
      message: 'Not sent: a fill is waiting for the position to update; retry once it does.',
    });
  });

  it('waits for an unheard market send outcome on a flat side', () => {
    const book = enforcedRiskBook({
      plannedStops: { long: 59000 },
      extraEntries: [{ side: OrderSide.Buy, price: 60000, nativeSize: 0.01, marketFilled: true, stop: null }],
    });
    expect(enforceOpeningRisk(book, marketBuy(60000, 0.001), 'refuse')).toMatchObject({
      send: false,
      message: 'Not sent: an order is still pending; retry once its outcome arrives.',
    });
    expect(enforceOpeningRisk({ ...book, extraEntries: [] }, marketBuy(60000, 0.001), 'refuse').send).toBe(true);
  });

  it('offers a closer entry stop when removal is refused', () => {
    const book = enforcedRiskBook({
      plannedStops: { long: 59_000 },
      orders: [limitEntry(PositionSide.Long, 59_900, 0.001, { stopLoss: 59_000 })],
    });
    expect(decideEntryStopAmend(book, book, PositionSide.Long, { fromStop: 59_000, toStop: null })).toMatchObject({
      message:
        "Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. Move it closer.",
    });
  });

  it('offers cancellation where a closer entry stop cannot be checked', () => {
    const book = enforcedRiskBook({ positionsLoaded: false });
    expect(decideEntryStopAmend(book, book, PositionSide.Long, { fromStop: 59_000, toStop: null })).toMatchObject({
      message:
        "Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. Cancel the entry instead.",
    });
  });

  it('keeps the accepted unheard take-profit close limitation explicit', () => {
    // The venue closed and dropped its stop; the host still holds the pre-close position frame.
    const stale = enforcedRiskBook({
      positions: [openPosition(PositionSide.Long, 0.01, 60_000)],
      orders: [stopOrder(PositionSide.Long, 59_000)],
    });
    expect(enforceOpeningRisk(stale, marketBuy(60_000, 0.001), 'cap')).toMatchObject({
      send: true,
      sends: [{ bracketStop: null }],
    });
  });

  it('waits for an unnamed resting send instead of offering an unavailable cancel', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(PositionSide.Long, 0.01, 60_000)],
      orders: [stopOrder(PositionSide.Long, 59_000)],
      extraEntries: [{ side: OrderSide.Buy, price: 59_900, nativeSize: 0.001, marketFilled: false }],
    });
    expect(enforceOpeningRisk(book, marketBuy(60_000, 0.001), 'refuse')).toMatchObject({
      send: false,
      message:
        'Not sent. The resting entry buy 0.001 at 59900 has no stop loss this app can read, so its risk cannot be measured. An order update is pending; retry once it arrives.',
    });
  });

  it('waits for a cancellation in flight instead of asking for it again', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(PositionSide.Long, 0.01, 60_000)],
      orders: [
        stopOrder(PositionSide.Long, 59_000),
        limitEntry(PositionSide.Long, 59_900, 0.001, { status: OrderStatus.Canceling }),
      ],
    });
    expect(enforceOpeningRisk(book, marketBuy(60_000, 0.001), 'refuse')).toMatchObject({
      send: false,
      message:
        'Not sent. The resting entry buy 0.001 at 59900 has no stop loss this app can read, so its risk cannot be measured. An order update is pending; retry once it arrives.',
    });
  });

  it('tolerates loss rounding without treating a real native lot as flat', () => {
    const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1e-8, price: 1e-8 } };
    const stop = 90.0000004;
    const maxLoss = 9.9999997;
    expect(100 - stop).toBeLessThan(maxLoss);
    const book = enforcedRiskBook({
      market,
      referencePrice: 100,
      bufferBps: 0,
      plannedStops: { long: stop },
      maxLoss: { kind: 'amount', value: maxLoss },
    });
    expect(enforceOpeningRisk(book, marketBuy(100, 1), 'refuse').send).toBe(true);
    expect(
      readEnforcedRiskBudget(
        enforcedRiskBook({
          ...{ market, referencePrice: 100, bufferBps: 0 },
          positions: [openPosition(PositionSide.Long, 1e-8, 100, market)],
        }),
        PositionSide.Long,
      )?.stopState,
    ).toBe('none');
  });

  for (const side of [PositionSide.Long, PositionSide.Short]) {
    const price = (p: number) => (side === PositionSide.Long ? p : 200 - p);
    const buy = side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell;
    const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } };
    const book = (maxLoss: number) =>
      enforcedRiskBook({
        market,
        referencePrice: 100,
        bufferBps: 0,
        positions: [openPosition(side, 1, 100, market)],
        maxLoss: { kind: 'amount', value: maxLoss },
        farthestBrackets: side === PositionSide.Long ? { long: 80 } : { short: 120 },
        orders: [
          stopOrder(side, price(90)),
          limitEntry(side, price(98), 1, { id: 'a' }),
          limitEntry(side, price(95), 1, { id: 'b' }),
          limitEntry(side, price(95), 1, { id: 'c' }),
        ],
      });
    it(`${side}: a zero raw budget still searches lots within the loss-rounding tolerance`, () => {
      const at = enforcedRiskBook({
        market: { ...market, precision: { amount: 0.001, price: 0.0001 } },
        referencePrice: 100,
        bufferBps: 0,
        positions: [openPosition(side, 1, 100, market)],
        maxLoss: { kind: 'amount', value: 10 },
        orders: [stopOrder(side, price(90))],
      });
      const candidate = { side: buy, legs: [{ price: price(90.0001), nativeSize: 0.01, marketFilled: false }] };
      const outcome = enforceOpeningRisk(at, candidate, 'cap');
      expect(outcome).toMatchObject({
        send: true,
        capped: true,
        nativeSize: 0.005,
        sends: [{ bracketStop: price(90) }],
      });
      for (let lots = 1; lots <= 5; lots++) {
        expect(
          enforceOpeningRisk(at, { ...candidate, legs: [{ ...candidate.legs[0], nativeSize: lots / 1000 }] }, 'refuse')
            .send,
        ).toBe(true);
      }
      expect(
        enforceOpeningRisk(at, { ...candidate, legs: [{ ...candidate.legs[0], nativeSize: 0.006 }] }, 'refuse').send,
      ).toBe(false);
    });
    it(`${side}: cancels amend layers linked through reservation metadata`, () => {
      const layer = { side: buy, price: price(89), nativeSize: 1, marketFilled: false };
      const at = {
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          bufferBps: 0,
          positions: [openPosition(side, 1, 100, market)],
          maxLoss: { kind: 'amount', value: 100 },
          orders: [stopOrder(side, price(95)), limitEntry(side, price(90), 1, { id: 'entry' })],
          extraEntries: [layer],
        }),
        reservationOf: (entry: typeof layer) => (entry === layer ? { sendId: 'amend', orderId: 'entry' } : undefined),
      };
      const candidate = { side: buy, legs: [{ price: 100, nativeSize: 1, marketFilled: true }] };
      expect(enforceOpeningRisk(at, candidate, 'refuse')).toMatchObject({
        send: false,
        message: `Not sent. The resting entry ${buy} 1 at ${price(90)} has no stop loss this app can read, so its risk cannot be measured. Cancel it.`,
      });
      expect(
        enforceOpeningRisk(
          { ...at, orders: at.orders.filter((order) => order.id !== 'entry'), extraEntries: [] },
          candidate,
          'refuse',
        ).send,
      ).toBe(true);
    });
    it(`${side}: closer advice checks the edited order and its host bracket metadata`, () => {
      const a = limitEntry(side, price(91), 1, { id: 'a' });
      const b = limitEntry(side, price(95), 1, { id: 'b', stopLoss: price(90) });
      const at = {
        ...enforcedRiskBook({
          market: { ...market, precision: { amount: 1, price: 1 } },
          referencePrice: 100,
          bufferBps: 0,
          maxLoss: { kind: 'amount', value: 1000 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [stopOrder(side, price(80)), a, b],
        }),
        bracketStopOf: (order: { id: string }) => (order.id === 'a' ? price(90) : undefined),
      };
      expect(decideEntryStopAmend(at, at, side, { orderId: 'a', fromStop: price(90), toStop: null })).toMatchObject({
        kind: 'refuse',
        message:
          "Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. Cancel the entry instead.",
      });
      expect(decideEntryStopAmend(at, at, side, { orderId: 'b', fromStop: price(90), toStop: null })).toMatchObject({
        kind: 'refuse',
        message:
          "Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. Move it closer.",
      });
    });
    it(`${side}: a cancel cannot remove a heard fill sharing the order id`, () => {
      const fill = { id: 'entry', side: buy, price: price(95), nativeSize: 1, marketFilled: true, filled: true };
      const at = enforcedRiskBook({
        market,
        referencePrice: 100,
        bufferBps: 0,
        positions: [openPosition(side, 1, 100, market)],
        maxLoss: { kind: 'amount', value: 40 },
        orders: [stopOrder(side, price(90)), limitEntry(side, price(95), 1, { id: 'entry' })],
        extraEntries: [fill],
      });
      const candidate = {
        side: buy,
        attachedStop: price(80),
        legs: [{ price: 100, nativeSize: 1, marketFilled: true }],
      };
      const refused = enforceOpeningRisk(at, candidate, 'refuse');
      const message = `Not sent. The resting entry ${buy} 1 at ${price(95)} has no stop loss this app can read, so its risk cannot be measured. The fill ${buy} 1 at ${price(95)}, not in the position yet, has no stop loss this app can read, so its risk cannot be measured. Retry when the position updates.`;
      expect(refused).toMatchObject({ send: false, message });
      expect(
        enforceOpeningRisk({ ...at, extraEntries: [{ ...fill, id: undefined }] }, candidate, 'refuse'),
      ).toMatchObject({ send: false, message });
      const cancelled = { ...at, orders: at.orders.filter((order) => order.id !== 'entry') };
      expect(enforceOpeningRisk(cancelled, candidate, 'refuse').send).toBe(false);
      expect(enforceOpeningRisk({ ...cancelled, extraEntries: [] }, candidate, 'refuse').send).toBe(true);
      const funded = {
        ...at,
        extraEntries: [
          { ...fill, stop: price(80) },
          { ...fill, filled: false, marketFilled: false, stop: price(80) },
        ],
        policy: { kind: 'enforced' as const, bufferBps: 0, maxLoss: { kind: 'amount' as const, value: 55 } },
      };
      expect(enforceOpeningRisk(funded, candidate, 'refuse')).toMatchObject({
        send: false,
        message: `Not sent. The resting entry ${buy} 1 at ${price(95)} has no stop loss this app can read, so its risk cannot be measured. Cancel it.`,
      });
      expect(
        enforceOpeningRisk(
          { ...funded, orders: cancelled.orders, extraEntries: [funded.extraEntries[0]] },
          candidate,
          'refuse',
        ).send,
      ).toBe(true);
      expect(
        enforceOpeningRisk(
          {
            ...funded,
            orders: funded.orders.map((order) =>
              order.id === 'entry' ? { ...order, status: OrderStatus.Canceling } : order,
            ),
          },
          candidate,
          'refuse',
        ),
      ).toMatchObject({
        send: false,
        message: `Not sent. The resting entry ${buy} 1 at ${price(95)} has no stop loss this app can read, so its risk cannot be measured. An order update is pending; retry once it arrives.`,
      });
    });
    it(`${side}: names every cancellation needed to admit the requested order`, () => {
      const candidate = {
        side: buy,
        attachedStop: price(85),
        legs: [{ price: price(95), nativeSize: 1, marketFilled: false }],
      };
      const outcome = enforceOpeningRisk(book(50), candidate, 'refuse');
      expect(outcome).toMatchObject({
        send: false,
        message: `Not sent. Cancel the resting entries ${buy} 1 at ${price(98)} and ${buy} 1 at ${price(95)}, then retry this order.`,
      });
      if (outcome.send || outcome.decision.kind !== 'refuse') throw new Error('expected refusal');
      const ids = new Set(outcome.decision.unknownBracketEntries?.map((entry) => entry.orderId));
      expect(ids).toEqual(new Set(['a', 'b']));
      expect(
        enforceOpeningRisk(
          { ...book(50), orders: book(50).orders.filter((order) => !ids.has(order.id)) },
          candidate,
          'refuse',
        ).send,
      ).toBe(true);
    });
    it(`${side}: omits a repair alternative that only permits a capped opening`, () => {
      const at = {
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          bufferBps: 0,
          positions: [openPosition(side, 1, 100, market)],
          maxLoss: { kind: 'amount', value: 100 },
          orders: [stopOrder(side, price(80)), limitEntry(side, price(90), 1, { id: 'unread' })],
        }),
        entryStopReplacementOf: () => ({ scope: 'order' as const, replacesPrevious: true }),
      };
      const candidate = {
        side: buy,
        attachedStop: price(99),
        legs: [{ price: 100, nativeSize: 80, marketFilled: true }],
      };
      const repaired = {
        ...at,
        orders: at.orders.map((order) => (order.id === 'unread' ? { ...order, stopLoss: price(89.99) } : order)),
      };
      expect(decideEntryStopAmend(at, at, side, { orderId: 'unread', toStop: price(89.99) })).toEqual({
        kind: 'allow',
      });
      expect(enforceOpeningRisk(repaired, candidate, 'refuse')).toMatchObject({
        send: false,
        decision: { kind: 'cap' },
      });
      expect(
        enforceOpeningRisk({ ...at, orders: at.orders.filter((order) => order.id !== 'unread') }, candidate, 'refuse')
          .send,
      ).toBe(true);
      expect(enforceOpeningRisk(at, candidate, 'refuse')).toMatchObject({
        send: false,
        message: `Not sent. The resting entry ${buy} 1 at ${price(90)} has no stop loss this app can read, so its risk cannot be measured. Cancel it.`,
      });
      const small = { ...candidate, legs: [{ ...candidate.legs[0], nativeSize: 1 }] };
      expect(enforceOpeningRisk(repaired, small, 'refuse').send).toBe(true);
      expect(enforceOpeningRisk(at, small, 'refuse')).toMatchObject({
        send: false,
        message: `Not sent. The resting entry ${buy} 1 at ${price(90)} has no stop loss this app can read, so its risk cannot be measured. Add a stop loss at ${price(89.99)}, or cancel it.`,
      });
    });
    it(`${side}: keeps the size refusal when stop repair cannot clear the requested size`, () => {
      const at = enforcedRiskBook({
        market,
        referencePrice: 100,
        bufferBps: 0,
        positions: [openPosition(side, 1, 100, market)],
        maxLoss: { kind: 'amount', value: 100 },
        orders: [stopOrder(side, price(80)), limitEntry(side, price(90), 1, { id: 'unread' })],
      });
      const candidate = {
        side: buy,
        attachedStop: price(99),
        legs: [{ price: 100, nativeSize: 200, marketFilled: true }],
      };
      const outcome = enforceOpeningRisk(
        { ...at, entryStopReplacementOf: () => ({ scope: 'order', replacesPrevious: true }) },
        candidate,
        'refuse',
      );
      expect(outcome).toMatchObject({
        send: false,
        message: `Not sent. Only 80 fits within the max loss. The resting entry ${buy} 1 at ${price(90)} has no stop loss this app can read, so its risk cannot be measured.`,
      });
    });
    it(`${side}: gives the order's own refusal before the unread-entry cause`, () => {
      const candidate = {
        side: buy,
        attachedStop: price(85),
        legs: [{ price: price(75), nativeSize: 1, marketFilled: false }],
      };
      const at = { ...book(10), positions: [] };
      // the uncheckable cause names no cancel of its own, so the trade's warning gives the one instruction
      const entries = [
        { orderId: 'b', side: buy, price: price(95), nativeSize: 1 },
        { orderId: 'c', side: buy, price: price(95), nativeSize: 1 },
      ];
      // TEAL-540 names the blockers without a cancellation the order's own refusal would still meet
      const cause = `This order or a resting entry would fill past the last stop loss, with no stop to close it. Blocking entries with no readable stop loss: ${buy} 1 at ${price(95)} and ${buy} 1 at ${price(95)}.`;
      const warning = {
        message: `The trade is still unbounded. The resting entries ${buy} 1 at ${price(95)} and ${buy} 1 at ${price(95)} may fill without a stop loss. To protect the trade, cancel them.`,
        messageInfo: { kind: 'unboundedTrade', params: { entries } },
        entries,
      };
      expect(enforceOpeningRisk(at, candidate, 'refuse')).toEqual({
        send: false,
        decision: {
          kind: 'refuse',
          reason: 'beyondLastStop',
          reducingSize: 0,
          openingSize: 1,
          warning,
        },
        message: `Not sent. ${cause} ${warning.message}`,
        messageInfo: {
          kind: 'openingRefused',
          params: {
            closing: 'none',
            why: {
              kind: 'unboundedTrade',
              params: {
                entries,
                preceding: { kind: 'openingUnreadBlockers', params: { entries } },
              },
            },
          },
        },
      });
      expect(enforceOpeningRisk({ ...at, orders: [] }, candidate, 'refuse').send).toBe(false);
    });
  }

  it('places a resting rider bracket strictly beyond its limit', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(PositionSide.Long, 0.01, 60_000)],
      orders: [stopOrder(PositionSide.Long, 59_000)],
    });
    const outcome = enforceOpeningRisk(book, limitBuy(59_000, 0.001), 'refuse');
    expect(outcome.send).toBe(true);
    if (outcome.send) expect(outcome.sends[0].bracketStop).toBeLessThan(59_000);
  });

  it.each([PositionSide.Long, PositionSide.Short])(
    '%s: a flat planned bracket is strictly past the limit too',
    (side) => {
      const isLong = side === PositionSide.Long;
      const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 1 } };
      const book = enforcedRiskBook({
        market,
        referencePrice: 100,
        bufferBps: 0,
        plannedStops: isLong ? { long: 90 } : { short: 110 },
        maxLoss: { kind: 'amount', value: 10 },
      });
      const candidate = {
        side: isLong ? OrderSide.Buy : OrderSide.Sell,
        legs: [{ price: isLong ? 90 : 110, nativeSize: 1, marketFilled: false }],
      };
      expect(enforceOpeningRisk(book, candidate, 'cap')).toMatchObject({
        send: true,
        sends: [{ bracketStop: isLong ? 89 : 111 }],
      });
      expect(
        enforceOpeningRisk(
          { ...book, policy: { kind: 'enforced', bufferBps: 0, maxLoss: { kind: 'amount', value: 0.5 } } },
          candidate,
          'cap',
        ),
      ).toMatchObject({
        send: false,
        message:
          'Not sent. A resting entry needs a stop loss strictly past its limit. Even the smallest size would take this trade past its max loss.',
      });
    },
  );

  it.each([PositionSide.Long, PositionSide.Short])(
    '%s: caps an equal-price rider at the nearest valid bracket',
    (side) => {
      const isLong = side === PositionSide.Long;
      const price = (p: number) => (isLong ? p : 200 - p);
      const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 1 } };
      const book = enforcedRiskBook({
        market,
        referencePrice: 100,
        bufferBps: 0,
        positions: [openPosition(side, 1, 100, market)],
        orders: [stopOrder(side, price(90))],
        maxLoss: { kind: 'amount', value: 50 },
      });
      const candidate = (at: number, size: number) => ({
        side: isLong ? OrderSide.Buy : OrderSide.Sell,
        legs: [{ price: price(at), nativeSize: size, marketFilled: false }],
      });
      // Master used bracket 90 at limit 90; bracket 89 costs one per lot plus 11 on the held lot.
      for (const requested of [1, 39, 40, 100]) {
        expect(enforceOpeningRisk(book, candidate(90, requested), 'cap')).toMatchObject({
          send: true,
          nativeSize: Math.min(requested, 39),
          capped: requested > 39,
          sends: [{ bracketStop: price(89) }],
        });
      }
      expect(enforceOpeningRisk(book, candidate(91, 100), 'cap')).toMatchObject({
        send: true,
        nativeSize: 40,
        sends: [{ bracketStop: price(90) }],
      });
      const off = { ...book, policy: { kind: 'off' as const } };
      for (const mode of ['cap', 'refuse'] as const) {
        expect(enforceOpeningRisk(off, candidate(90, 100), mode)).toEqual({
          send: true,
          nativeSize: 100,
          capped: false,
          decision: { kind: 'allow', why: 'modeOff' },
          sends: [{ nativeSize: 100, reduceOnly: false }],
        });
        expect(
          decideStopEdit(
            off,
            side,
            { orderId: 'missing', fromPrice: price(90), toPrice: price(80) },
            mode === 'cap' ? 'snap' : 'refuse',
          ),
        ).toEqual({ kind: 'allow' });
      }
      expect(decideEntryStopAmend(off, off, side, { orderId: 'missing', toStop: null })).toEqual({ kind: 'allow' });
      expect(readEnforcedRiskBudget(off, side)).toBeNull();
    },
  );

  it.each([PositionSide.Long, PositionSide.Short])('%s: never snaps to an unpriced stop-limit tick', (side) => {
    const isLong = side === PositionSide.Long;
    const price = (p: number) => (isLong ? p : 200 - p);
    const market = { ...LINEAR_BTCUSDT, precision: { amount: 1, price: 0.5 } };
    const book = enforcedRiskBook({
      market,
      referencePrice: 100,
      bufferBps: 0,
      positions: [openPosition(side, 1, 100, market)],
      maxLoss: { kind: 'amount', value: 10 },
      farthestBrackets: isLong ? { long: 60 } : { short: 140 },
      orders: [
        stopOrder(side, price(75), 2, { id: 'edit', extra: { conditionalOrderPrice: price(80) } }),
        stopOrder(side, price(95), 0, { id: 'other', extra: { conditionalOrderPrice: price(90) } }),
        limitEntry(side, price(98), 2, { id: 'entry', stopLoss: price(60) }),
      ],
    });
    const edit = { orderId: 'edit', fromPrice: price(75), toPrice: price(99) };
    // short of its limit it still protects nothing, before or after: the edit changes no risk and passes (TEAL-493),
    // but a snap never lands on such a tick, which the walk does not price
    expect(decideStopEdit(book, side, { ...edit, toPrice: price(79.5) }, 'refuse')).toEqual({ kind: 'allow' });
    expect(decideStopEdit(book, side, edit, 'snap')).toMatchObject({ kind: 'refuse', maxLossPrice: null });
    const controls = [
      { book: { ...book, orders: book.orders.filter((order) => order.id !== 'entry') }, expected: 94.5 },
      {
        book: {
          ...book,
          orders: book.orders.map((order) => (order.id === 'edit' ? { ...order, extra: undefined } : order)),
        },
        expected: 97.5,
      },
    ];
    for (const control of controls) {
      expect(decideStopEdit(control.book, side, edit, 'snap')).toEqual({
        kind: 'snap',
        price: price(control.expected),
      });
      expect(decideStopEdit(control.book, side, { ...edit, toPrice: price(control.expected) }, 'refuse')).toEqual({
        kind: 'allow',
      });
    }
  });

  it('keeps a no-plan refusal explicit instead of offering an unrequested close-first action', () => {
    const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 1 } };
    const book = enforcedRiskBook({
      market,
      referencePrice: 100,
      bufferBps: 0,
      positions: [openPosition(PositionSide.Long, 1, 100, market)],
      orders: [stopOrder(PositionSide.Long, 90)],
      maxLoss: { kind: 'amount', value: 10 },
    });
    const candidate = limitBuy(90, 1);
    expect(enforceOpeningRisk(book, candidate, 'cap')).toMatchObject({
      send: false,
      message:
        'Not sent. A resting entry needs a stop loss strictly past its limit. Even the smallest size would take this trade past its max loss.',
    });
    expect(enforceOpeningRisk({ ...book, positions: [], orders: [] }, candidate, 'cap')).toMatchObject({
      send: false,
      decision: { reason: 'noStop' },
    });
  });

  it.each([
    { seed: 483001, run: 198, size: 2 },
    { seed: 20483001, run: 1433, size: 1 },
  ])('seed $seed/run $run: a valid rider bracket must fit even when an equal-price bracket used to fit', ({ size }) => {
    const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 1 } };
    for (const side of [PositionSide.Long, PositionSide.Short]) {
      const stop = side === PositionSide.Long ? 90 : 110;
      const bracket = side === PositionSide.Long ? 89 : 111;
      const book = enforcedRiskBook({
        market,
        referencePrice: 100,
        bufferBps: 0,
        positions: [openPosition(side, size, 100, market)],
        orders: [stopOrder(side, stop)],
        maxLoss: { kind: 'amount', value: size * 10 },
      });
      const candidate = {
        side: side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell,
        legs: [{ price: stop, nativeSize: 1, marketFilled: false }],
      };
      expect(enforceOpeningRisk(book, candidate, 'cap')).toMatchObject({
        send: false,
        decision: { reason: 'exceedsMaxLoss' },
        message:
          'Not sent. A resting entry needs a stop loss strictly past its limit. Even the smallest size would take this trade past its max loss.',
      });
      expect(
        enforceOpeningRisk({ ...book, positions: [], orders: [] }, { ...candidate, attachedStop: bracket }, 'cap').send,
      ).toBe(true);
    }
  });
});

describe('nearest passing stop tick', () => {
  for (const side of [PositionSide.Long, PositionSide.Short]) {
    const price = (p: number) => (side === PositionSide.Long ? p : 200 - p);
    const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 1 } };
    it(`${side}: searches past an old unpriced stop-limit trigger`, () => {
      const book = enforcedRiskBook({
        market,
        referencePrice: 100,
        bufferBps: 0,
        maxLoss: { kind: 'amount', value: 8 },
        positions: [openPosition(side, 1, 100, market)],
        orders: [
          stopOrder(side, price(95)),
          stopOrder(side, price(85), 0, { id: 'edit', extra: { conditionalOrderPrice: price(88) } }),
        ],
      });
      const edit = { orderId: 'edit', fromPrice: price(85), toPrice: price(97) };
      expect(decideStopEdit(book, side, edit, 'snap')).toEqual({ kind: 'snap', price: price(94) });
      expect(decideStopEdit(book, side, { ...edit, toPrice: price(94) }, 'refuse')).toEqual({ kind: 'allow' });
    });
    it(`${side}: searches the nearer passing interval even when its midpoint fails`, () => {
      const book = enforcedRiskBook({
        market: { ...market, precision: { amount: 1, price: 0.01 } },
        referencePrice: 100,
        bufferBps: 0,
        maxLoss: { kind: 'amount', value: 13 },
        positions: [openPosition(side, 1, 100, market)],
        orders: [
          stopOrder(side, price(94), 0, { id: 'edit' }),
          stopOrder(side, price(90)),
          limitEntry(side, price(95), 2, { stopLoss: undefined }),
          limitEntry(side, price(98), 1, { stopLoss: undefined }),
        ],
      });
      const known = { ...book, bracketStopOf: () => null };
      const edit = { orderId: 'edit', fromPrice: price(94), toPrice: price(99) };
      expect(decideStopEdit(known, side, edit, 'snap')).toEqual({ kind: 'snap', price: price(97.99) });
      expect(decideStopEdit(known, side, { ...edit, toPrice: price(97.99) }, 'refuse')).toEqual({ kind: 'allow' });
    });
    it(`${side}: includes prices admitted by the exact-world fallback`, () => {
      const book = enforcedRiskBook({
        market,
        referencePrice: 100,
        bufferBps: 0,
        positions: [openPosition(side, 2, 100, market)],
        maxLoss: { kind: 'amount', value: 10 },
        farthestBrackets: side === PositionSide.Long ? { long: 60 } : { short: 140 },
        orders: [
          stopOrder(side, price(70), 0, { id: 'edit', extra: { conditionalOrderPrice: price(65) } }),
          stopOrder(side, price(75), 1),
          limitEntry(side, price(83), 1, { stopLoss: price(75) }),
        ],
      });
      const edit = { orderId: 'edit', fromPrice: price(70), toPrice: price(99) };
      expect(decideStopEdit(book, side, { ...edit, toPrice: price(74) }, 'refuse')).toEqual({ kind: 'allow' });
      const result = decideStopEdit(book, side, edit, 'snap');
      expect(result).toMatchObject({ kind: 'snap' });
      if (result.kind === 'snap') {
        expect(decideStopEdit(book, side, { ...edit, toPrice: result.price }, 'refuse')).toEqual({ kind: 'allow' });
        for (let p = price(result.price) + 1; p < 99; p++)
          expect(decideStopEdit(book, side, { ...edit, toPrice: price(p) }, 'refuse').kind).not.toBe('allow');
      }
    });
    it(`${side}: snaps an unpriced sized stop-limit to the nearest exact admission`, () => {
      const withFees = { ...market, takerFee: 0.0005, precision: { amount: 1, price: 0.5 } };
      const book = enforcedRiskBook({
        market: withFees,
        referencePrice: 100,
        bufferBps: 0,
        positions: [openPosition(side, 2, 100, withFees)],
        maxLoss: { kind: 'amount', value: 10 },
        orders: [
          stopOrder(side, price(82), 2, { id: 'edit', extra: { conditionalOrderPrice: price(84) } }),
          stopOrder(side, price(90), 2),
        ],
      });
      const edit = { orderId: 'edit', fromPrice: price(82), toPrice: price(99) };
      expect(decideStopEdit(book, side, edit, 'snap')).toEqual({ kind: 'snap', price: price(89.5) });
      expect(decideStopEdit(book, side, { ...edit, toPrice: price(89.5) }, 'refuse')).toEqual({ kind: 'allow' });
      expect(decideStopEdit(book, side, { ...edit, toPrice: price(90) }, 'refuse').kind).toBe('refuse');
    });
  }
});

describe('ledger flat input contract', () => {
  it.each(['net', 'long', 'short'] as const)(
    '%s: explicit flat absorbs a closing fill; missing or null stays unknown',
    (leg) => {
      const side = leg === 'short' ? OrderSide.Sell : OrderSide.Buy;
      const other = side === OrderSide.Buy ? OrderSide.Sell : OrderSide.Buy;
      const trade = { account: 'test', symbol: 'BTC/USDT:USDT', leg };
      const reserved = reserveSend(NO_RESERVATIONS, {
        ...trade,
        sendId: 'close',
        side: other,
        closeOnly: true,
        venueOrderIds: ['order'],
        price: 60_000,
        nativeSize: 1,
        marketFilled: true,
      });
      const state = recordFill(
        reserved,
        { ...trade, side: other, orderId: 'order', price: 60_000, nativeSize: 1, heardAt: 1 },
        leg === 'net' && side === OrderSide.Sell ? -1 : 1,
      );
      for (const positions of [{}, { [leg]: null }]) {
        expect(absorbFills(state, trade.account, trade.symbol, positions)).toBe(state);
      }
      expect(absorbFills(state, trade.account, trade.symbol, { [leg]: 0 }).sends).toEqual([]);
    },
  );
});

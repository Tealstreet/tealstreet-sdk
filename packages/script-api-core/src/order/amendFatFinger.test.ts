import type { Order } from '@tealstreet/safe-cex/src/types';
import type { AmendFatFingerInput } from './amendFatFinger';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderType } from '@tealstreet/safe-cex/src/types';
import { amendFatFingerProblem } from './amendFatFinger';
import { attachedLegParent } from './attachedLegs';

type Edit = Omit<Partial<AmendFatFingerInput>, 'current' | 'next'> & {
  readonly from?: readonly [total: number, price: number];
  readonly to: readonly [total: number, price: number];
};

/** Ten contracts at 40 against a limit of 440, unless said otherwise. */
const problem = ({ from = [10, 40], to, ...rest }: Edit) =>
  amendFatFingerProblem({
    limit: 440,
    type: OrderType.Limit,
    reduceOnly: false,
    closesPosition: false,
    markPrice: 40,
    isInverse: false,
    notionalOf: (total, price) => total * price,
    ...rest,
    current: { total: from[0], price: from[1] },
    next: { total: to[0], price: to[1] },
  });
const stop = { type: OrderType.StopLoss };

describe('amendFatFingerProblem', () => {
  it('refuses only a raise past the limit', () => {
    expect(problem({ to: [11, 40] })).toBeUndefined();
    expect(problem({ to: [12, 40] })).toEqual({ kind: 'overLimit', notional: 480 });
    expect(problem({ to: [10, 45] })).toEqual({ kind: 'overLimit', notional: 450 });
    expect(problem({ from: [20, 40], to: [19, 40] })).toBeUndefined();
    expect(problem({ from: [20, 40], to: [20, 39] })).toBeUndefined();
    expect(problem({ to: [12, 40], limit: 0 })).toBeUndefined();
  });

  it.each<[string, Partial<AmendFatFingerInput>]>([
    ['a reduce-only order', { reduceOnly: true }],
    ['a whole-position stop', { ...stop, closesPosition: true }],
    ['a standalone take profit', { type: OrderType.TakeProfit }],
  ])('never refuses %s, even with no price', (_name, order) => {
    expect(problem({ ...order, to: [1000, 400] })).toBeUndefined();
    expect(problem({ ...order, to: [1000, 0], markPrice: 0 })).toBeUndefined();
  });

  it('holds an attached stop to its entry’s size: at it, just above it, and when it is unknown', () => {
    const attached = { ...stop, limit: 1, entry: { total: 12, price: 40 } };
    expect(problem({ ...attached, to: [12, 40] })).toBeUndefined();
    expect(problem({ ...attached, to: [12.001, 40] })?.kind).toBe('overLimit');
    expect(problem({ ...attached, entry: { total: Number.NaN, price: 40 }, to: [12, 40] })?.kind).toBe('overLimit');
    // Its entry's size never excuses a limit order.
    expect(problem({ limit: 1, entry: { total: 12, price: 40 }, to: [12, 40] })?.kind).toBe('overLimit');
  });

  // The row both adapters make of an entry's take profit, whose size they send as the entry's (TEAL-1177).
  it('holds the attached take profit of Bitget and ApeX Omni to its entry’s size', () => {
    const entry = {
      id: '7',
      type: OrderType.Limit,
      side: OrderSide.Buy,
      symbol: 'XRPUSDT',
      amount: 12,
      price: 40,
    } as Order;
    const leg = { ...entry, id: '7__take_profit', parentId: '7', type: OrderType.TakeProfit, side: OrderSide.Sell };
    const parent = attachedLegParent(leg, [entry, leg]);
    expect(parent).toBe(entry);
    const attached = { type: leg.type, limit: 1, entry: { total: entry.amount, price: entry.price } };
    expect(problem({ ...attached, to: [12, 40] })).toBeUndefined();
    expect(problem({ ...attached, to: [13, 40] })?.kind).toBe('overLimit');
    expect(problem({ ...attached, limit: 520, to: [13, 40] })).toBeUndefined();
    expect(problem({ ...attached, entry: { total: Number.NaN, price: 40 }, to: [11, 40] })?.kind).toBe('overLimit');
    expect(problem({ ...attached, entry: { total: Number.NaN, price: 40 }, to: [9, 40] })).toBeUndefined();
    expect(problem({ ...attached, entry: { total: Number.NaN, price: 40 }, to: [10, 400] })).toBeUndefined();
    expect(problem({ ...attached, reduceOnly: true, to: [13, 40] })).toBeUndefined();
  });

  it.each([OrderType.StopLoss, OrderType.TakeProfit])(
    'values an attached %s at its entry’s price when highest',
    (type) => {
      // A sell entry resting at 50, above the mark of 40.
      const attached = { type, limit: 600, from: [10, 30] as const, entry: { total: 12, price: 50 } };
      expect(problem({ ...attached, to: [13, 30] })).toEqual({ kind: 'overLimit', notional: 650 });
      expect(problem({ ...attached, limit: 650, to: [13, 30] })).toBeUndefined();
      expect(problem({ ...attached, to: [12, 30] })).toBeUndefined();
    },
  );

  it.each([0, Number.NaN])('refuses to grow an attached stop past an entry whose price is unknown (%s)', (price) => {
    const attached = { ...stop, limit: 1_000_000, entry: { total: 12, price } };
    expect(problem({ ...attached, to: [13, 40] })).toEqual({ kind: 'unknownPrice' });
    expect(problem({ ...attached, to: [12, 40] })).toBeUndefined();
    expect(problem({ ...attached, to: [10, 400] })).toBeUndefined();
    const inverse = { isInverse: true, notionalOf: (total: number) => total * 100 };
    expect(problem({ ...attached, ...inverse, to: [13, 40] })).toBeUndefined();
  });

  it('prices a stop at the higher of its trigger and the mark, and never refuses a trigger move', () => {
    expect(problem({ ...stop, from: [10, 1], to: [12, 1] })).toEqual({ kind: 'overLimit', notional: 480 });
    expect(problem({ ...stop, from: [10, 50], to: [11, 50] })).toEqual({ kind: 'overLimit', notional: 550 });
    expect(problem({ ...stop, limit: 1, to: [10, 4000] })).toBeUndefined();
    expect(problem({ ...stop, limit: 1, from: [Number.NaN, 40], to: [Number.NaN, 4000] })).toBeUndefined();
  });

  it('refuses a raise whose price is unknown, and lets the same order be lowered', () => {
    for (const price of [0, Number.NaN]) {
      expect(problem({ from: [10, price], to: [11, price] })).toEqual({ kind: 'unknownPrice' });
      expect(problem({ from: [10, price], to: [9, price] })).toBeUndefined();
    }
    for (const markPrice of [0, Number.NaN]) {
      expect(problem({ ...stop, to: [11, 40], markPrice })).toEqual({ kind: 'unknownPrice' });
    }
    // An inverse contract is worth the same at any price.
    const inverse = { isInverse: true, notionalOf: (total: number) => total * 100 };
    expect(problem({ ...inverse, limit: 1100, from: [10, 0], to: [11, 0] })).toBeUndefined();
    expect(problem({ ...inverse, limit: 1100, from: [10, 0], to: [12, 0] })?.kind).toBe('overLimit');
  });

  it('refuses a raise whose size is unknown, and treats any size edit of an unknown size as a raise', () => {
    expect(problem({ from: [Number.NaN, 40], to: [Number.NaN, 41] })).toEqual({ kind: 'unknownSize' });
    expect(problem({ from: [Number.NaN, 40], to: [Number.NaN, 39] })).toBeUndefined();
    expect(problem({ from: [Number.NaN, 40], to: [12, 40] })?.kind).toBe('overLimit');
    expect(problem({ from: [Number.NaN, 40], to: [11, 40] })).toBeUndefined();
  });
});

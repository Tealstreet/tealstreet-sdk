import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { enforceOpeningRisk, readEnforcedRiskBudget } from './enforcedRisk';
import { enforcedRiskBook, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';

/** A partial stop must still be worth the venue's minimum when it fires (TEAL-1424). */
describe.each([
  { side: PositionSide.Long, at: (offset: number) => 60_000 - offset },
  { side: PositionSide.Short, at: (offset: number) => 60_000 + offset },
])('a partial stop and the minimum ($side)', ({ side, at }) => {
  // 0.001 is worth about $59 at these stops
  const minimum = { long: 100, short: 100 };
  const lossOf = (held: number, orders: Order[], partialStopMinimum: typeof minimum | null = minimum) => {
    const book = enforcedRiskBook({ positions: held > 0 ? [openPosition(side, held, 60_000)] : [], orders });
    return readEnforcedRiskBudget({ ...book, partialStopMinimum: partialStopMinimum ?? undefined }, side)
      ?.committedLoss;
  };
  const stop = (offset: number, size: number) => stopOrder(side, at(offset), size);

  it('bounds the trade while it closes all of it, or is worth enough', () => {
    expect(lossOf(0.001, [stop(500, 0.001)])).toBeLessThan(2);
    expect(lossOf(0.001, [stop(500, 0.002)])).toBeLessThan(2);
    expect(lossOf(0.004, [stop(500, 0.002), stop(500, 0.002)])).toBeLessThan(5);
  });

  it('does not once it is a small part, without a minimum it does', () => {
    const orders = [stop(500, 0.003), stop(500, 0.001)];
    expect(lossOf(0.004, orders, null)).toBeLessThan(5);
    expect(lossOf(0.004, orders)).toBe(Infinity);
    // several small ones together are each still a part
    expect(lossOf(0.002, [stop(500, 0.001), stop(500, 0.001)])).toBe(Infinity);
  });

  it('counts the last part, once nearer stops have closed the rest', () => {
    expect(lossOf(0.004, [stop(500, 0.003), stop(600, 0.001)])).toBeLessThan(5);
  });

  it('changes nothing beside a stop for the whole position', () => {
    expect(lossOf(0.004, [stop(500, 0), stop(400, 0.001)])).toBeLessThan(5);
  });

  it('judges it against the entries that fill before it, not those after', () => {
    const entry = (offset: number) => limitEntry(side, at(offset), 0.002, { stopLoss: at(900) });
    expect(lossOf(0.001, [stop(500, 0.001), entry(300)])).toBe(Infinity);
    expect(lossOf(0.001, [stop(500, 0.001), entry(600)])).toBeLessThan(5);
  });

  it('holds the stops entries bring to it too', () => {
    const entry = (offset: number, size = 0.001) => limitEntry(side, at(offset), size, { stopLoss: at(900) });
    expect(lossOf(0, [entry(300)])).toBeLessThan(2);
    expect(lossOf(0, [entry(300), entry(400)])).toBe(Infinity);
    expect(lossOf(0, [entry(300, 0.002), entry(400, 0.002)])).toBeLessThan(5);
  });

  it('refuses an add whose own small stop fires while the rest is open, not one that closes what is left', () => {
    const add = (nativeSize: number, offset: number) =>
      enforceOpeningRisk(
        {
          ...enforcedRiskBook({ positions: [openPosition(side, 0.004, 60_000)], orders: [stop(500, 0.004)] }),
          partialStopMinimum: minimum,
        },
        {
          side: side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell,
          legs: [{ price: 60_000, nativeSize, marketFilled: true }],
          attachedStop: at(offset),
          ownStop: true,
        },
        'cap',
      );
    expect(add(0.001, 400).send).toBe(false);
    expect(add(0.001, 900)).toMatchObject({ send: true, capped: false });
    expect(add(0.002, 400)).toMatchObject({ send: true, capped: false });
  });
});

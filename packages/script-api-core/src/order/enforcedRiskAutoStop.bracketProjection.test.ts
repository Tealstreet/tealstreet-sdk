import { describe, expect, it } from 'vitest';
import type { Order } from '@tealstreet/safe-cex/src/types';
import { OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  autoStopBook,
  autoStopEntryBracketMovable,
  autoStopOpening,
  enforceOpeningRisk,
  readEnforcedRiskBudget,
} from './enforcedRisk';
import { enforcedRiskBook, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';

const Long = PositionSide.Long;

describe('Auto SL bracket projection (TEAL-736)', () => {
  it("moves an entry by its row's stop only: a child stop row does not make its bracket movable", () => {
    const entry = limitEntry(Long, 98, 1, { id: 'entry' });
    const child = stopOrder(Long, 90, 1, { id: 'child', parentId: 'entry' });
    for (const leg of [
      child,
      { ...child, status: OrderStatus.Canceling },
      { ...child, type: OrderType.TakeProfit, price: 110 },
      { ...child, symbol: 'OTHER' },
      { ...child, price: NaN },
    ]) {
      const book = {
        ...enforcedRiskBook({ referencePrice: 100, orders: [entry, leg] }),
        bracketStopOf: (order: Order) => (order.id === 'entry' ? 90 : undefined),
      };
      expect(autoStopEntryBracketMovable(book, Long, book.orders[0])).toBe(false);
      const moved = autoStopBook(book, Long, 97);
      expect(moved.orders[0]).toBe(book.orders[0]);
      expect(moved.bracketStopOf?.(moved.orders[0])).toBe(90);
    }
    const shown = enforcedRiskBook({ referencePrice: 100, orders: [{ ...entry, stopLoss: 90 }, child] });
    expect(autoStopEntryBracketMovable(shown, Long, shown.orders[0])).toBe(true);
    expect(autoStopBook(shown, Long, 97).orders.map((order) => order.stopLoss ?? order.price)).toEqual([97, 97]);
  });

  it('keeps an entry that may carry two brackets, and moves one whose known stops repeat', () => {
    const book = enforcedRiskBook({
      referencePrice: 100,
      orders: [limitEntry(Long, 98, 1, { id: 'entry', stopLoss: 90 })],
    });
    const known = (stops: number[]) => ({ ...book, knownStopsOf: () => stops });
    expect(autoStopEntryBracketMovable(known([90, 90]), Long, book.orders[0])).toBe(true);
    expect(autoStopBook(known([90, 90]), Long, 97).orders[0].stopLoss).toBe(97);
    expect(autoStopEntryBracketMovable(known([85, 90]), Long, book.orders[0])).toBe(false);
    expect(autoStopBook(known([85, 90]), Long, 97).orders[0]).toBe(book.orders[0]);
  });

  it('does not blame the entry bound when a reserved bracket keeps the smallest add out', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(Long, 0.919, 44_512)],
      orders: [
        stopOrder(Long, 43_463.1, 0, { id: 'whole', close: true }),
        limitEntry(Long, 44_200, 0.5, { id: 'e1', stopLoss: 43_463.1 }),
      ],
      extraEntries: [
        {
          side: OrderSide.Buy,
          price: 44_000,
          nativeSize: 0.538,
          marketFilled: false,
          stop: 43_463.1,
          knownStops: [43_463.1],
          id: 'reserved',
        },
      ],
      referencePrice: 44_535,
      maxLoss: { kind: 'amount', value: 1_729.2 },
      farthestBrackets: { long: 43_463.1 },
    });
    const refusal = autoStopOpening(book, Long, [{ price: 44_535, nativeSize: 5, marketFilled: true }]);
    expect(refusal).toMatchObject({ kind: 'none', reason: 'noFit' });
    expect(refusal).not.toHaveProperty('blockedBy');
    expect(autoStopBook(book, Long, 43_900).extraEntries).toBe(book.extraEntries);
  });

  it('admits a listed-world fit without moving a partly filled entry bracket', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(Long, 0.919, 44_512)],
      orders: [
        stopOrder(Long, 43_463.1, 0, { id: 'whole', close: true }),
        limitEntry(Long, 44_200, 0.5, { id: 'e1', stopLoss: 43_463.1, filled: 0.1 }),
        limitEntry(Long, 44_000, 0.538, { id: 'e2', stopLoss: 43_463.1 }),
      ],
      referencePrice: 44_535,
      maxLoss: { kind: 'amount', value: 1_729.2 },
      farthestBrackets: { long: 43_463.1 },
    });
    const result = autoStopOpening(book, Long, [{ price: 44_535, nativeSize: 0.136, marketFilled: true }]);
    expect(result).toMatchObject({ kind: 'price', sentSize: 0.136 });
    if (result.kind !== 'price') throw new Error('expected a fit');
    const projected = autoStopBook(book, Long, result.price);
    expect(projected.orders.find((order) => order.id === 'e1')?.stopLoss).toBe(43_463.1);
    const admitted = enforceOpeningRisk(
      projected,
      { side: OrderSide.Buy, legs: result.legs, attachedStop: result.price },
      'refuse',
    );
    expect(admitted.send).toBe(true);
    expect(admitted.decision).toMatchObject({ committedLoss: expect.any(Number), maxLoss: 1_729.2 });
    if ('committedLoss' in admitted.decision) expect(admitted.decision.committedLoss).toBeLessThanOrEqual(1_729.2);
    const deepestFilled = {
      ...book,
      orders: book.orders.map((order) =>
        order.id === 'e1' ? { ...order, filled: 0 } : order.id === 'e2' ? { ...order, filled: 0.1 } : order,
      ),
    };
    const refused = autoStopOpening(deepestFilled, Long, [{ price: 44_535, nativeSize: 0.136, marketFilled: true }]);
    expect(refused).toMatchObject({ kind: 'none', reason: 'noFit' });
    expect(refused).not.toHaveProperty('blockedBy');
  });

  it('lists exact worlds with known stops equal to the resolved bracket, but rejects alternatives', () => {
    const book = enforcedRiskBook({
      positions: [openPosition(Long, 0.06, 60_000)],
      orders: [
        stopOrder(Long, 58_542, 0, { id: 'whole' }),
        limitEntry(Long, 59_190.5, 0.023, { id: 'entry', stopLoss: 58_931.75 }),
      ],
      referencePrice: 60_000,
      maxLoss: { kind: 'amount', value: 100 },
      farthestBrackets: { long: 58_931.75 },
    });
    const loss = (known?: number[]) =>
      readEnforcedRiskBudget(
        { ...book, ...(known ? { knownStopsOf: (order: Order) => (order.id === 'entry' ? known : undefined) } : {}) },
        Long,
      )?.committedLoss;
    expect(loss()).toBeLessThan(100);
    expect(loss([58_931.75])).toBe(loss());
    expect(loss([58_931.75, 58_000])).toBeGreaterThan(100);
  });
});

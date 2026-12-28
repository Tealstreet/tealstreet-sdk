import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { enforceOpeningRisk, readEnforcedRiskBudget } from './enforcedRisk';
import { enforcedRiskBook, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';

/** A position whose sized stop covers it, a resting entry with its own stop, and a second one that brings its own. */
describe.each([
  { side: PositionSide.Long, at: (offset: number) => 60_000 - offset },
  { side: PositionSide.Short, at: (offset: number) => 60_000 + offset },
])('a second resting add with its own stop ($side)', ({ side, at }) => {
  const entrySide = side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell;
  const bookOf = (first: Order, stopped = 0.03, extra: Order[] = []) =>
    enforcedRiskBook({
      positions: [openPosition(side, 0.03, 60_000)],
      orders: [stopOrder(side, at(500), stopped), first, ...extra],
      attachedStopOnResting: true,
    });
  const add = (book: ReturnType<typeof bookOf>, nativeSize: number, attachedStop?: number) =>
    enforceOpeningRisk(
      book,
      {
        side: entrySide,
        legs: [{ price: at(100), nativeSize, marketFilled: false }],
        ...(attachedStop === undefined ? {} : { attachedStop }),
      },
      'cap',
    );
  const first = limitEntry(side, at(100), 0.01, { stopLoss: at(500) });

  it.each([400, 500, 600])('is sent whole with its stop %s away', (offset) => {
    const outcome = add(bookOf(first), 0.01, at(offset));
    expect(outcome).toMatchObject({
      send: true,
      capped: false,
      sends: [{ nativeSize: 0.01, bracketStop: at(offset) }],
    });
  });

  it('is priced as the trade reads once it rests', () => {
    const { decision } = add(bookOf(first), 0.01, at(600));
    const second = { ...limitEntry(side, at(100), 0.01, { stopLoss: at(600) }), id: 'second' };
    const resting = readEnforcedRiskBudget(bookOf(first, 0.03, [second]), side);
    expect(decision.kind).toBe('fits');
    expect(resting?.committedLoss).toBeCloseTo((decision as { committedLoss: number }).committedLoss, 9);
  });

  it('is still sized down to the max loss', () => {
    const outcome = add(bookOf(first), 1, at(500));
    expect(outcome).toMatchObject({ send: true, capped: true });
    expect(outcome.send && outcome.nativeSize).toBeLessThan(0.5);
  });

  it('is still refused with no stop of its own, or beside an unstopped part', () => {
    expect(add(bookOf(first), 0.01).send).toBe(false);
    expect(add(bookOf(first, 0.02), 0.01, at(500)).send).toBe(false);
  });
});

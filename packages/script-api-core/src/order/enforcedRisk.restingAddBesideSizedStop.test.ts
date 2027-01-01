import { describe, expect, it } from 'vitest';

import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { enforceOpeningRisk, readEnforcedRiskBudget } from './enforcedRisk';
import { enforcedRiskBook, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';

/**
 * A venue leaves the sized stop an entry was sent with beside the whole stop auto stop loss keeps nearer. The whole stop
 * closes the trade first, so an add that rests is bounded by it, as one at the market already was.
 */
describe.each([
  { side: PositionSide.Long, at: (offset: number) => 60_000 - offset },
  { side: PositionSide.Short, at: (offset: number) => 60_000 + offset },
])('a resting add beside a leftover sized stop ($side)', ({ side, at }) => {
  const entrySide = side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell;
  const whole = stopOrder(side, at(800), 0, { id: 'whole' });
  const leftover = stopOrder(side, at(1_000), 0.08, { id: 'leftover' });
  const bookOf = (orders = [whole, leftover]) =>
    enforcedRiskBook({ positions: [openPosition(side, 0.08, 60_000)], orders, attachedStopOnResting: false });
  const add = (book: ReturnType<typeof bookOf>, nativeSize: number, { price = 400, own = false, stop = 800 } = {}) =>
    enforceOpeningRisk(
      book,
      {
        side: entrySide,
        legs: [{ price: at(price), nativeSize, marketFilled: false }],
        attachedStop: at(stop),
        ...(own ? { ownStop: true as const } : {}),
      },
      'cap',
    );

  it.each([{ own: false }, { own: true }])('goes whole within the max loss (trader’s own stop: $own)', ({ own }) => {
    expect(add(bookOf(), 0.03, { own })).toMatchObject({
      send: true,
      capped: false,
      sends: [{ nativeSize: 0.03, bracketStop: at(800) }],
    });
  });

  it('loses what the same add does without the leftover, and what it reads once it rests', () => {
    const lossOf = (outcome: ReturnType<typeof add>) => (outcome.decision as { committedLoss: number }).committedLoss;
    const beside = lossOf(add(bookOf(), 0.03));
    expect(beside).toBeCloseTo(lossOf(add(bookOf([whole]), 0.03)), 6);
    const rested = bookOf([whole, leftover, limitEntry(side, at(400), 0.03, { stopLoss: at(800) })]);
    expect(readEnforcedRiskBudget(rested, side)?.committedLoss).toBeCloseTo(beside, 6);
  });

  it('is sized down to what fits', () => {
    const outcome = add(bookOf(), 1);
    expect(outcome).toMatchObject({ send: true, capped: true });
    const sent = outcome.send ? outcome.nativeSize : 0;
    expect(add(bookOf(), sent)).toMatchObject({ send: true, capped: false });
    expect(add(bookOf(), sent + 0.001)).toMatchObject({ capped: true });
  });

  it('is still cut where only the leftover closes the position', () => {
    const outcome = add(bookOf([leftover]), 0.03);
    expect(outcome).toMatchObject({ send: true, capped: true });
    expect(outcome.send && outcome.nativeSize).toBeLessThan(0.03);
  });

  it('counts the add without its stop too under auto stop loss, but not with the trader’s own', () => {
    // the nearer leftover closes the position and the whole stop goes with it: a bare add then has only 0.01 stopped
    const orders = [
      stopOrder(side, at(800), 0, { id: 'whole', extra: { stopScope: 'position' } }),
      stopOrder(side, at(300), 0.08, { id: 'nearer' }),
      stopOrder(side, at(1_000), 0.01, { id: 'farther' }),
    ];
    expect(add(bookOf(orders), 0.03, { own: true })).toMatchObject({ send: true, capped: false });
    const auto = add(bookOf(orders), 0.03);
    expect(auto.send && !auto.capped).toBe(false);
  });
});

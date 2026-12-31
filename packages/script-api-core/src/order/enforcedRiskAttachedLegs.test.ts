import { describe, expect, it } from 'vitest';

import { OrderSide, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { limitEntry, stopOrder } from './enforcedRisk.fixtures';
import { foldAttachedLegs, isWorkingOpeningRow } from './enforcedRiskAttachedLegs';

/** Bybit's `<entry>__stop_loss` rows (TEAL-563/564): a leg closes its entry's fill and never opens. */
describe('foldAttachedLegs', () => {
  const entry = limitEntry(PositionSide.Long, 59_500, 0.01, { id: 'entry' });
  const leg = {
    ...stopOrder(PositionSide.Long, 59_000, 0.01, { id: 'entry__stop_loss' }),
    reduceOnly: false,
    parentId: 'entry',
  };

  it('folds a cloned stop leg into its entry as the entry stop', () => {
    const folded = foldAttachedLegs([entry, leg]);
    expect(folded).toHaveLength(1);
    expect(folded[0]).toMatchObject({ id: 'entry', stopLoss: 59_000 });
  });

  it('never reads the leg as an opening order on the other side', () => {
    expect(isWorkingOpeningRow(leg, OrderSide.Sell, [entry, leg])).toBe(false);
  });

  it('leaves a row whose parent is not in the book', () => {
    expect(foldAttachedLegs([leg])).toEqual([leg]);
  });

  it('keeps the farther of the entry own stop and its leg', () => {
    const folded = foldAttachedLegs([{ ...entry, stopLoss: 58_500 }, leg]);
    expect(folded[0].stopLoss).toBe(58_500);
  });

  it('does not treat a reduce-only stop with a parent id as a leg', () => {
    const reduceOnly = { ...leg, reduceOnly: true, type: OrderType.StopLoss };
    expect(foldAttachedLegs([entry, reduceOnly])).toHaveLength(2);
  });
});

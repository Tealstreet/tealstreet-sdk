import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { OrderStopScope, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideEnforcedRisk, readEnforcedRiskBudget } from './enforcedRisk';
import {
  enforcedRiskBook,
  limitEntry,
  LINEAR_BTCUSDT,
  marketBuy,
  marketSell,
  openPosition,
  stopOrder,
} from './enforcedRisk.fixtures';

/**
 * A flat cancels what is tied to the position: Bybit's Full and Partial TP/SL, a filled entry's attached stop included
 * ("The system will cancel these orders if the position is closed"). Neither the budget nor a decision may count it
 * once the trade can go flat before it fires. Each book is mirrored for a short.
 */
describe('enforced risk: a flat cancels position-tied stops (TEAL-575, TEAL-587)', () => {
  const positionScope = { extra: { stopScope: OrderStopScope.Position } } as const;
  for (const side of [PositionSide.Long, PositionSide.Short]) {
    const isLong = side === PositionSide.Long;
    const at = (value: number) => (isLong ? value : 200 - value);
    const opening = isLong ? marketBuy : marketSell;
    const knownStopless = (order: Order) => (order.id.startsWith('bare') ? null : undefined);

    /**
     * TEAL-575: held 1 @ 100, a reduce-only stop for 1.5 at 71, two position-tied stops for 1 each at 61.5 and stopless
     * buys for 1 at 82 and 65. Cancel the buy at 82 (or let it fill 0.5) and the 71 flattens the trade, the venue
     * cancels both 61.5s, and the buy at 65 fills with nothing to close it.
     */
    const ladder = (scope: OrderStopScope) => ({
      ...enforcedRiskBook({
        market: { ...LINEAR_BTCUSDT, precision: { amount: 0.5, price: 0.01 } },
        bufferBps: 5,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 100 },
        positions: [openPosition(side, 1, 100)],
        orders: [
          stopOrder(side, at(71), 1.5, { id: 's1' }),
          stopOrder(side, at(61.5), 1, { id: 's2', extra: { stopScope: scope } }),
          stopOrder(side, at(61.5), 1, { id: 's3', extra: { stopScope: scope } }),
          limitEntry(side, at(82), 1, { id: 'bare82' }),
          limitEntry(side, at(65), 1, { id: 'bare65' }),
        ],
      }),
      bracketStopOf: knownStopless,
    });

    it(`${side}: the strict walk drops position stops past a flat reachable by cancelling an entry (TEAL-575)`, () => {
      const book = ladder(OrderStopScope.Position);
      expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
      expect(decideEnforcedRisk(book, opening(100, 0.5)).kind).toBe('refuse');
    });

    it(`${side}: standalone stops survive that flat, so the same ladder stays bounded (TEAL-575 control)`, () => {
      const book = ladder(OrderStopScope.Standalone);
      expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeLessThan(100);
      expect(decideEnforcedRisk(book, opening(100, 0.5)).kind).toBe('fits');
    });

    /**
     * TEAL-587: held 1 @ 100, a position-scoped Full stop at 90 and a stopless buy for 1 at 88. A market add stopped at
     * 86 is a Partial bracket on Bybit: the 90 flattens the trade, the venue cancels that bracket with the position,
     * and the buy at 88 fills with no stop. The listing may not clear it by keeping the bracket past the flat.
     */
    const fullStop = (withBare: boolean) => ({
      ...enforcedRiskBook({
        market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } },
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 200 },
        positions: [openPosition(side, 1, 100)],
        orders: [
          stopOrder(side, at(90), 0, { id: 'full', ...positionScope }),
          ...(withBare ? [limitEntry(side, at(88), 1, { id: 'bare88' })] : []),
        ],
      }),
      bracketStopOf: knownStopless,
    });

    it(`${side}: an add's per-order bracket goes with the position, so a later stopless entry is unbounded (TEAL-587)`, () => {
      const book = fullStop(true);
      expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
      const decision = decideEnforcedRisk(book, opening(100, 1, { attachedStop: at(86) }));
      expect(decision.kind).toBe('refuse');
    });

    it(`${side}: with nothing resting past the flat the same add fits (TEAL-587 control)`, () => {
      // both lots at 86: the add's bracket may replace the Full stop
      const decision = decideEnforcedRisk(fullStop(false), opening(100, 1, { attachedStop: at(86) }));
      expect(decision).toMatchObject({ kind: 'fits', committedLoss: 28 });
    });
  }
});

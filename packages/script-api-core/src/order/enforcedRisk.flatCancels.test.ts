import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStopScope, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideEnforcedRisk, decideOpeningAmend, decideStopEdit, readEnforcedRiskBudget } from './enforcedRisk';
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

    /**
     * Reviews A and B of #4302: a position stop moved past that flat closes nothing in the per-order walk, so it gave
     * no stopped part to hold to TEAL-496, and a farther edit on an unbounded trade passed. Both still refuse.
     */
    it(`${side}: a position stop moved past a reachable flat keeps the stopped-part rule (review A of #4302)`, () => {
      const book = {
        ...enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 50 },
          positions: [openPosition(side, 1, 100)],
          orders: [
            limitEntry(side, at(95), 1, { id: 'bare95' }),
            stopOrder(side, at(90), 1, { id: 'standalone', extra: { stopScope: OrderStopScope.Standalone } }),
            stopOrder(side, at(70), 1, { id: 'partial', ...positionScope }),
            limitEntry(side, at(50), 1, { id: 'bare50' }),
          ],
        }),
        bracketStopOf: knownStopless,
      };
      // cancel the buy at 50 afterwards and the venue loses 10 + 90 against a max loss of 50
      const edit = { orderId: 'partial', fromPrice: at(70), toPrice: at(5), fromNativeSize: 1, toNativeSize: 1 };
      expect(decideStopEdit(book, side, { ...edit, reduceOnly: true }, 'refuse').kind).toBe('refuse');
    });

    it(`${side}: a farther position stop past a reachable flat on an unbounded trade refuses (review B of #4302)`, () => {
      const book = {
        ...enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, precision: { amount: 0.5, price: 0.01 } },
          bufferBps: 5,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 18 },
          positions: [openPosition(side, 0.5, 100)],
          orders: [
            stopOrder(side, at(90), 1.5, { id: 's0', ...positionScope }),
            stopOrder(side, at(85), 0.5, { id: 's1', ...positionScope }),
            limitEntry(side, at(96), 1, { id: 'bare96' }),
            limitEntry(side, at(48.5), 1, { id: 'bare48' }),
          ],
        }),
        bracketStopOf: knownStopless,
      };
      // cancel the buy at 48.5 afterwards and the venue goes from 11.18 to 26.17 past a max loss of 18
      const edit = { orderId: 's0', fromPrice: at(90), toPrice: at(77.5), fromNativeSize: 1.5, toNativeSize: 1.5 };
      for (const mode of ['refuse', 'snap'] as const) {
        expect(decideStopEdit(book, side, { ...edit, reduceOnly: true }, mode).kind).not.toBe('allow');
      }
    });

    /**
     * Round 2 of #4302: with stops set aside before the edit and none after, the stopped part before read Infinity and
     * gave a farther edit unlimited headroom. Held 1 @ 100, a position stop for 1 at 90, a position stop at 70 and a
     * stopless buy at 80: moving the 90 to 75 grows the stopped part, and cancelling the buy then loses 25 past 20.
     */
    it.each([
      ['for 0.5 (review A P2)', 0.5, 0, 20, 75],
      ['for 1 (review A P1)', 1, 0, 20, 75],
      ['for 0.5 beside a standalone 90 (review B)', 0.5, 5, 18, 78],
    ])(`${side}: a farther edit from a set-aside stopped part refuses, the 70 %s`, (_, size70, bps, maxLoss, to) => {
      const book = {
        ...enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, takerFee: bps / 10_000, precision: { amount: 0.5, price: 0.01 } },
          bufferBps: bps,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: maxLoss },
          positions: [openPosition(side, 1, 100)],
          orders: [
            stopOrder(side, at(90), 1, bps > 0 ? { id: 'moved' } : { id: 'moved', ...positionScope }),
            stopOrder(side, at(70), size70, { id: 'far', ...positionScope }),
            limitEntry(side, at(80), 1, { id: 'bare80' }),
          ],
        }),
        bracketStopOf: knownStopless,
      };
      const edit = { orderId: 'moved', fromPrice: at(90), toPrice: at(to), fromNativeSize: 1, toNativeSize: 1 };
      for (const mode of ['refuse', 'snap'] as const) {
        const decision = decideStopEdit(book, side, { ...edit, reduceOnly: true }, mode);
        expect(decision.kind === 'allow' || (decision.kind === 'snap' && decision.price === at(to))).toBe(false);
      }
    });

    /**
     * Round 3 of #4302: an opening amend took `max(maxLoss, loss before)` from a reading that set stops aside, which
     * over-reads (110.26 where the venue is 70.30). Moving the buy at 85 to 92 took the venue to 77.30 past 20.
     */
    it(`${side}: an opening amend gets no headroom from a reading with stops set aside (review A of #4302)`, () => {
      const book = {
        ...enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, precision: { amount: 0.5, price: 0.01 } },
          bufferBps: 5,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 20 },
          positions: [openPosition(side, 1, 100)],
          orders: [
            stopOrder(side, at(90), 1, { id: 'p90', ...positionScope }),
            stopOrder(side, at(80), 1, { id: 'p80', ...positionScope }),
            stopOrder(side, at(40), 0, { id: 'standalone', extra: { stopScope: OrderStopScope.Standalone } }),
            limitEntry(side, at(95), 1, { id: 'bare95' }),
            limitEntry(side, at(85), 1, { id: 'bare85' }),
          ],
        }),
        bracketStopOf: knownStopless,
      };
      for (const mode of ['refuse', 'snap'] as const) {
        const decision = decideOpeningAmend(book, { orderId: 'bare85', toPrice: at(92), toNativeSize: 1 }, mode);
        expect(decision.kind).not.toBe('allow');
      }
    });

    /**
     * Review B of #4302 at 0d08180: a set-aside reading before already lists every entry as beyond the last stop, so a
     * closer edit found none stranded anew. Moving the first stop past a stopless buy flattens the trade before it fills,
     * the venue cancels the position stops at 60 and both buys fill against the standalone stop alone.
     */
    it.each([
      ['R1', 2, 93, [stopOrder(side, at(81), 2, { id: 'moved', ...positionScope })], 81, 88.5, 2],
      ['R2', 0.5, 111, [stopOrder(side, at(91.5), 0.5, { id: 'moved', ...positionScope })], 91.5, 99.5, 0.5],
    ] as const)(
      `${side}: a closer edit is judged against no set-aside reading (%s)`,
      (_, held, maxLoss, moved, from, to, size) => {
        const book = {
          ...enforcedRiskBook({
            market: { ...LINEAR_BTCUSDT, precision: { amount: 0.5, price: 0.01 } },
            bufferBps: 5,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: maxLoss },
            positions: [openPosition(side, held, 100)],
            orders: [
              ...moved,
              ...(held === 2
                ? [
                    stopOrder(side, at(60), 1, { id: 'far', ...positionScope }),
                    stopOrder(side, at(60), 0.5, { id: 'standalone', extra: { stopScope: OrderStopScope.Standalone } }),
                    limitEntry(side, at(87.5), 0.5, { id: 'bareNear' }),
                    limitEntry(side, at(74.5), 1, { id: 'bareFar' }),
                  ]
                : [
                    stopOrder(side, at(58.5), 0.5, {
                      id: 'standalone',
                      extra: { stopScope: OrderStopScope.Standalone },
                    }),
                    stopOrder(side, at(58.5), 1.5, { id: 'far', ...positionScope }),
                    limitEntry(side, at(97.5), 0.5, { id: 'bareNear' }),
                    limitEntry(side, at(75), 1, { id: 'bareFar' }),
                  ]),
            ],
          }),
          bracketStopOf: knownStopless,
        };
        const edit = {
          orderId: 'moved',
          fromPrice: at(from),
          toPrice: at(to),
          fromNativeSize: size,
          toNativeSize: size,
        };
        expect(decideStopEdit(book, side, { ...edit, reduceOnly: true }, 'refuse').kind).toBe('refuse');
        const snapped = decideStopEdit(book, side, { ...edit, reduceOnly: true }, 'snap');
        expect(snapped.kind === 'allow' || (snapped.kind === 'snap' && snapped.price === at(to))).toBe(false);
      },
    );

    it(`${side}: with every entry filling before the reachable flat nothing is set aside (review B of #4302)`, () => {
      const book = {
        ...enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, precision: { amount: 0.5, price: 0.01 } },
          bufferBps: 5,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 1, 100)],
          orders: [
            stopOrder(side, at(80), 1, { id: 'partial', ...positionScope }),
            stopOrder(side, at(60), 0, { id: 'full', ...positionScope }),
            limitEntry(side, at(87.5), 1, { id: 'bare87' }),
            limitEntry(side, at(82), 1, { id: 'bare82' }),
          ],
        }),
        bracketStopOf: knownStopless,
      };
      expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeCloseTo(isLong ? 69.78 : 70.02, 1);
    });

    it(`${side}: an at-once opening with nothing resting is not set aside by a sized flat (review B of #4302)`, () => {
      const book = enforcedRiskBook({
        market: { ...LINEAR_BTCUSDT, precision: { amount: 0.5, price: 0.01 } },
        bufferBps: 5,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 104 },
        positions: [openPosition(side, 1, 100)],
        orders: [
          stopOrder(side, at(97), 1.5, { id: 'partial', ...positionScope }),
          stopOrder(side, at(61.5), 0, { id: 'full', ...positionScope }),
        ],
      });
      expect(decideEnforcedRisk(book, opening(100, 1)).kind).toBe('fits');
    });

    /**
     * TEAL-1089: a smaller edit has no stranding views of its own, so the walk's reading after it must show a flat the
     * edit makes reachable. Held 0.015 @ 60,000, a whole stop-limit on the wrong side of its limit (it protects nothing),
     * a farther whole stop, and stopless buys for 0.004 at 59,470.5 and 0.005 at 57,709.5. Made 0.018 at 58,954 the
     * stop-limit works: with the first buy cancelled or part filled it flattens the trade, and a position-tied far stop
     * goes with it, leaving the second buy nothing to close it (the repro of #4290's review, then admitted).
     */
    const madeSmaller = (
      scope: OrderStopScope,
      without: readonly string[] = [],
      maxLoss = 200,
      more: readonly Order[] = [],
    ) => {
      const at60 = (value: number) => (isLong ? value : 120_000 - value);
      const book = {
        ...enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } },
          referencePrice: 60_000,
          maxLoss: { kind: 'amount', value: maxLoss },
          positions: [openPosition(side, 0.015, 60_000)],
          orders: [
            stopOrder(side, at60(58_814), 0, {
              id: 'near',
              reduceOnly: true,
              extra: { conditionalOrderPrice: at60(58_815) },
            }),
            stopOrder(side, at60(57_627), 0, { id: 'far', extra: { stopScope: scope } }),
            limitEntry(side, at60(59_470.5), 0.004, { id: 'bareNear' }),
            limitEntry(side, at60(57_709.5), 0.005, { id: 'bareFar' }),
            ...more,
          ].filter((order) => !without.includes(order.id)),
        }),
        bracketStopOf: knownStopless,
      };
      const edit = {
        orderId: 'near',
        fromPrice: at60(58_814),
        toPrice: at60(58_954),
        fromNativeSize: 'whole',
        toNativeSize: 0.018,
        reduceOnly: true,
      } as const;
      return (['refuse', 'snap'] as const).map((mode) => decideStopEdit(book, side, edit, mode));
    };

    it(`${side}: a stop made smaller so a flat strands a later entry names that entry to cancel, never snapped (TEAL-1089)`, () => {
      const [entrySide, price] = isLong ? [OrderSide.Buy, 57_709.5] : [OrderSide.Sell, 62_290.5];
      const entries = [{ orderId: 'bareFar', side: entrySide, price, nativeSize: 0.005 }];
      // at a max loss of 5 too: with that buy cancelled the edit lowers the worst loss from 42.97 to 19.08 (TEAL-559)
      for (const decision of [200, 5].flatMap((maxLoss) => madeSmaller(OrderStopScope.Position, [], maxLoss)))
        expect(decision).toEqual({
          kind: 'refuse',
          reason: 'beyondLastStop',
          maxLossPrice: null,
          messageInfo: {
            kind: 'stopEntriesStranded',
            params: { action: 'makeSmaller', entries, cancel: true, pastMarket: false },
          },
          message: `Stop not made smaller. The resting entry ${entrySide} 0.005 at ${price} would fill after the stops close the trade, with no stop loss to close it. Cancel it first.`,
          unknownBracketEntries: entries,
        });
    });

    it(`${side}: a smaller stop names no entry where cancelling it would not help or strands nothing (TEAL-1089)`, () => {
      // a buy past every stop leaves the trade unbounded with the stranded one cancelled too
      const past = limitEntry(side, isLong ? 57_000 : 63_000, 0.001, { id: 'barePast' });
      for (const decision of madeSmaller(OrderStopScope.Position, [], 200, [past])) {
        expect(decision).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
        expect(decision).not.toHaveProperty('unknownBracketEntries');
      }
      // no farther stop: the edit itself leaves size unstopped once the near buy fills, before any flat
      const [refused, snapped] = madeSmaller(OrderStopScope.Position, ['far', 'bareFar']);
      expect(refused).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
      expect(snapped).toMatchObject({ kind: 'snap', nativeSize: 0.019 });
    });

    it(`${side}: the same smaller edit passes where the flat strands nothing (TEAL-1089 control)`, () => {
      // the far stop survives the flat, or nothing rests past it
      for (const decision of [
        ...madeSmaller(OrderStopScope.Standalone),
        ...madeSmaller(OrderStopScope.Position, ['bareFar']),
      ])
        expect(decision).toEqual({ kind: 'allow' });
    });

    it(`${side}: with nothing resting past the flat the same add fits (TEAL-587 control)`, () => {
      // both lots at 86: the add's bracket may replace the Full stop
      const decision = decideEnforcedRisk(fullStop(false), opening(100, 1, { attachedStop: at(86) }));
      expect(decision).toMatchObject({ kind: 'fits', committedLoss: 28 });
    });
  }
});

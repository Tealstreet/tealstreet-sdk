import type { Order, Position } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskAutoStopOptions,
  EnforcedRiskBook,
  EnforcedRiskCandidate,
  EnforcedRiskLeg,
} from './enforcedRisk';

import { describe, expect, it } from 'vitest';

import { OrderSide, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  autoStopBook,
  autoStopOpening,
  autoStopPrice,
  enforceOpeningRisk,
  readEnforcedRiskBudget,
} from './enforcedRisk';
import { enforcedRiskBook, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';

/**
 * TEAL-621: `autoStopOpening` and the gate price an opening with one path. Whatever size `autoStopOpening` returns, the
 * gate (`enforceOpeningRisk`, in `cap` and in the ladder re-check's `refuse`) sends unchanged on the book it reads once
 * the host has moved the side's stops to the price (`autoStopBook`), with that price as the order's attached stop.
 */

const Long = PositionSide.Long;
const Short = PositionSide.Short;
const TICK = 0.1;
const round = (price: number) => Math.round(price / TICK) * TICK;
const lots = (size: number) => Math.round(size * 1_000) / 1_000;
const total = (legs: readonly EnforcedRiskLeg[]) => legs.reduce((sum, leg) => sum + leg.nativeSize, 0);

const seededRandom = (seed: number) => () => {
  let t = (seed += 0x6d2b79f5);
  t = Math.imul(t ^ (t >>> 15), t | 1);
  t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
  return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
};

type Options = Omit<EnforcedRiskAutoStopOptions, 'candidateLegs'>;

/** The gate's reading of what `autoStopOpening` returned: undefined where it priced nothing. */
const gateOf = (
  book: EnforcedRiskBook,
  side: PositionSide,
  legs: readonly EnforcedRiskLeg[],
  options: Options = {},
) => {
  const auto = autoStopOpening(book, side, legs, options);
  if (auto.kind !== 'price') return { auto };
  const world = autoStopBook(book, side, auto.price, options.stopOrderId);
  expect(world).not.toBeNull();
  const candidate: EnforcedRiskCandidate = {
    side: side === Long ? OrderSide.Buy : OrderSide.Sell,
    ...options.candidate,
    legs: auto.legs,
    attachedStop: auto.price,
  };
  return {
    auto,
    cap: enforceOpeningRisk(world!, candidate, 'cap'),
    refuse: enforceOpeningRisk(world!, candidate, 'refuse'),
  };
};

/** The gate sends exactly the legs `autoStopOpening` returned, uncapped, in both modes. */
const expectSentUnchanged = (result: ReturnType<typeof gateOf>, label = '') => {
  const { auto, cap, refuse } = result;
  if (auto.kind !== 'price') throw new Error(`${label} priced nothing: ${auto.reason}`);
  for (const outcome of [cap!, refuse!]) {
    expect(outcome.send, `${label} ${outcome.send ? '' : outcome.message}`).toBe(true);
    if (!outcome.send) continue;
    expect(outcome.capped, label).toBe(false);
    expect(['fits', 'allow'], label).toContain(outcome.decision.kind);
    const { decision } = outcome;
    if (decision.kind === 'fits') {
      expect(decision.reducingSize + decision.openingSize, label).toBeCloseTo(auto.sentSize, 9);
    }
  }
};

const withStop = (side: PositionSide, size: number, entry: number, stop: number, extra: Partial<Order> = {}) => ({
  positions: [openPosition(side, size, entry)],
  orders: [stopOrder(side, stop, 0, { id: 'whole', ...extra })],
});

describe('autoStopOpening is what the gate sends (TEAL-621)', () => {
  describe('1. brackets: each entry as the gate reads it', () => {
    it('moves a readable bracket looser than the price with the stop, as the host does', () => {
      const book = enforcedRiskBook({
        ...withStop(Long, 0.05, 60_000, 58_000),
        orders: [stopOrder(Long, 58_000, 0, { id: 'whole' }), limitEntry(Long, 59_000, 0.05, { stopLoss: 50_000 })],
      });
      const result = gateOf(book, Long, [{ price: 60_000, nativeSize: 0.05, marketFilled: true }], {
        stopOrderId: 'whole',
      });
      expectSentUnchanged(result);
      const shown = autoStopBook(book, Long, (result.auto as { price: number }).price, 'whole')!;
      expect(shown.orders.find((o) => o.side === OrderSide.Buy)?.stopLoss).toBe(
        (result.auto as { price: number }).price,
      );
    });

    it('prices an entry whose bracket was never read at the side record, as the gate does', () => {
      const unread = limitEntry(Long, 59_500, 0.02, { id: 'unread' });
      const base = {
        ...withStop(Long, 0.02, 60_000, 58_000),
        orders: [stopOrder(Long, 58_000, 0, { id: 'whole' }), unread],
      };
      const legs = [{ price: 60_000, nativeSize: 0.03, marketFilled: true }];
      const recorded = {
        ...enforcedRiskBook({ ...base, maxLoss: { kind: 'amount', value: 1_000 }, farthestBrackets: { long: 56_000 } }),
        bracketUnreadOf: (o: Order) => o.id === 'unread',
      };
      expectSentUnchanged(gateOf(recorded, Long, legs, { stopOrderId: 'whole' }));
      // with no record the gate cannot price that entry at any size: neither does auto stop loss
      const blind = {
        ...enforcedRiskBook({ ...base, maxLoss: { kind: 'amount', value: 1_000 }, farthestBrackets: {} }),
        bracketUnreadOf: (o: Order) => o.id === 'unread',
      };
      const none = autoStopOpening(blind, Long, legs, { stopOrderId: 'whole' });
      expect(none).toEqual({ kind: 'none', reason: 'unknown' });
    });

    it('prices an entry at the farther bracket its reservation holds', () => {
      const entry = limitEntry(Long, 59_500, 0.03, { id: 'held', stopLoss: 58_500 });
      const book = {
        ...enforcedRiskBook({
          ...withStop(Long, 0.02, 60_000, 58_000),
          maxLoss: { kind: 'amount', value: 1_000 },
          orders: [stopOrder(Long, 58_000, 0, { id: 'whole' }), entry],
        }),
        bracketStopOf: (o: Order) => (o.id === 'held' ? 52_000 : undefined),
      };
      expectSentUnchanged(
        gateOf(book, Long, [{ price: 60_000, nativeSize: 0.2, marketFilled: true }], { stopOrderId: 'whole' }),
      );
    });
  });

  describe('2. a one-way order on the other side closes before it opens', () => {
    const book = () => enforcedRiskBook(withStop(Long, 0.1, 60_000, 59_000));
    const sell = (nativeSize: number) => [{ price: 60_000, nativeSize, marketFilled: true }];
    const candidate = { side: OrderSide.Sell };

    it('keeps the closing part whole and prices only what opens', () => {
      const result = gateOf(book(), Short, sell(0.15), { candidate });
      expectSentUnchanged(result);
      expect(result.auto).toMatchObject({ kind: 'price', sentSize: 0.15 });
    });

    it('sizes down only past the closing part, which always goes', () => {
      const result = gateOf(book(), Short, sell(50), { candidate });
      expectSentUnchanged(result);
      const { sentSize } = result.auto as { sentSize: number };
      expect(sentSize).toBeGreaterThan(0.1);
      expect(sentSize).toBeLessThan(50);
    });
  });

  describe('3. liquidation moves toward the market as the order adds size', () => {
    it('clamps short of where liquidation lands once the order fills', () => {
      const amount = { kind: 'amount' as const, value: 100_000 };
      const book = enforcedRiskBook({ maxLoss: amount, ...withStop(Long, 1, 60_000, 50_000) });
      const legs = [{ price: 60_000, nativeSize: 1, marketFilled: true }];
      const options = { stopOrderId: 'whole', liquidationPrice: 54_000 };
      const result = gateOf(book, Long, legs, options);
      expectSentUnchanged(result);
      // 1 BTC from 60,000 loses 6,000 to 54,000; spread over 2 BTC from 60,000 that is 57,000, plus the 50 bps buffer
      expect(result.auto).toMatchObject({ kind: 'price', price: round(57_000 * 1.005), clampedByLiquidation: true });
      // the position alone is still clamped at today's liquidation
      expect(autoStopPrice(book, Long, options)).toMatchObject({ price: round(54_000 * 1.005) });
    });

    it('never moves liquidation away from the market', () => {
      const book = enforcedRiskBook({
        maxLoss: { kind: 'amount', value: 100_000 },
        ...withStop(Long, 1, 60_000, 50_000),
      });
      // a leg far below the entry: the spread estimate would land past today's liquidation
      const legs = [{ price: 40_000, nativeSize: 0.001, marketFilled: false }];
      const result = autoStopPrice(book, Long, { stopOrderId: 'whole', liquidationPrice: 54_000, candidateLegs: legs });
      expect(result.kind === 'price' ? result.price : 0).toBeLessThan(54_000 * 1.005 + TICK);
    });
  });

  describe('4. only the price that decides the answer can make it unknown', () => {
    // the host cannot read a bracket the search moves far out: every probe past 55,000 is a data gap
    const farUnread = (book: EnforcedRiskBook): EnforcedRiskBook => ({
      ...book,
      farthestBrackets: {},
      bracketUnreadOf: (o: Order) => o.side === OrderSide.Buy && (o.stopLoss ?? Infinity) < 55_000,
    });
    const book = () =>
      farUnread(
        enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 100_000 },
          ...withStop(Long, 0.1, 60_000, 58_000),
          orders: [stopOrder(Long, 58_000, 0, { id: 'whole' }), limitEntry(Long, 59_800, 0.01, { stopLoss: 58_000 })],
        }),
      );

    it('prices the farthest readable tick rather than calling the trade unknown', () => {
      const result = gateOf(book(), Long, [{ price: 60_000, nativeSize: 0.01, marketFilled: true }], {
        stopOrderId: 'whole',
      });
      expectSentUnchanged(result);
      expect((result.auto as { price: number }).price).toBeGreaterThanOrEqual(55_000);
    });

    it('sizes an order too big down, rather than calling it unknown', () => {
      const tight = {
        ...book(),
        policy: { kind: 'enforced' as const, maxLoss: { kind: 'amount' as const, value: 300 }, bufferBps: 10 },
      };
      const result = gateOf(tight, Long, [{ price: 60_000, nativeSize: 5, marketFilled: true }], {
        stopOrderId: 'whole',
      });
      expectSentUnchanged(result);
      expect((result.auto as { sentSize: number }).sentSize).toBeLessThan(5);
    });
  });

  describe('5. the budget offers what auto stop loss sends', () => {
    it('reads the available size from autoStopOpening when auto stop loss keeps the side', () => {
      const book = enforcedRiskBook({ maxLoss: { kind: 'amount', value: 200 } });
      const fill = { price: 60_000, marketFilled: true };
      const budget = readEnforcedRiskBudget(book, Long, fill, {});
      // flat with no stop the gate's own budget has nothing to size from; auto stop loss brings the stop
      expect(readEnforcedRiskBudget(book, Long, fill)?.availableSize).toBe(0);
      expect(budget?.availableSize).toBeGreaterThan(0);
      const result = gateOf(book, Long, [{ ...fill, nativeSize: budget!.availableSize! }]);
      expectSentUnchanged(result);
      expect((result.auto as { sentSize: number }).sentSize).toBeCloseTo(budget!.availableSize!, 9);
    });
  });

  describe('6. rounding: a ladder is sent as auto stop loss sized it', () => {
    it('admits the rounded rungs unchanged, including the ladder re-check that must not cap twice', () => {
      const book = enforcedRiskBook({ maxLoss: { kind: 'amount', value: 2 }, attachedStopOnResting: true });
      const legs = [
        { price: 59_900, nativeSize: 0.0013, marketFilled: false },
        { price: 59_700, nativeSize: 0.0037, marketFilled: false },
        { price: 59_500, nativeSize: 0.011, marketFilled: false },
      ];
      const result = gateOf(book, Long, legs);
      expectSentUnchanged(result);
      const { legs: sent } = result.auto as { legs: readonly EnforcedRiskLeg[] };
      for (const leg of sent)
        expect(Math.abs(leg.nativeSize / 0.001 - Math.round(leg.nativeSize / 0.001))).toBeLessThan(1e-6);
      expect(total(sent)).toBeLessThan(total(legs));
    });
  });

  it('property: for any book and order, the size autoStopOpening returns is sent unchanged by the gate', () => {
    let priced = 0;
    let sizedDown = 0;
    for (let run = 0; run < 300; run++) {
      const random = seededRandom(run + 621_000);
      const side = random() < 0.5 ? Long : Short;
      const sign = side === Long ? -1 : 1;
      const other = side === Long ? Short : Long;
      const hedge = random() < 0.25;
      const mode = hedge ? PositionMode.Hedged : PositionMode.OneWay;
      const positions: Position[] = [];
      const orders: Order[] = [];
      const reference = 60_000;
      const open = random() < 0.7;
      if (open) {
        positions.push({
          ...openPosition(side, lots(0.005 + random() * 0.2), round(reference + (random() - 0.5) * 600)),
          positionMode: mode,
        });
        if (random() < 0.8)
          orders.push(stopOrder(side, round(reference + sign * (100 + random() * 3_000)), 0, { id: 'whole' }));
      }
      // one-way, a position on the other side: the order closes it first
      const flip = !hedge && !open && random() < 0.4;
      if (flip) {
        positions.push(openPosition(other, lots(0.01 + random() * 0.1), reference));
        orders.push(stopOrder(other, round(reference - sign * 1_500), 0));
      }
      const unread = new Set<string>();
      const reserved = new Map<string, number>();
      const rungs = Math.floor(random() * 3);
      for (let i = 0; i < rungs; i++) {
        const price = round(reference + sign * (50 + random() * 800));
        const id = `entry${i}`;
        const roll = random();
        if (roll < 0.15) unread.add(id);
        else if (roll < 0.3) reserved.set(id, round(price + sign * (500 + random() * 3_000)));
        orders.push(
          limitEntry(side, price, lots(0.001 + random() * 0.03), {
            id,
            ...(unread.has(id) ? {} : { stopLoss: round(price + sign * (20 + random() * 2_000)) }),
          }),
        );
      }
      const book: EnforcedRiskBook = {
        ...enforcedRiskBook({
          maxLoss:
            random() < 0.5
              ? { kind: 'amount', value: 20 + random() * 400 }
              : { kind: 'percentOfAdjustedBalance', value: 0.2 + random() * 2 },
          positions,
          orders,
          referencePrice: reference,
          farthestBrackets:
            random() < 0.5 ? { [side === Long ? 'long' : 'short']: round(reference + sign * 4_000) } : {},
          reduceOnlyMarket: random() < 0.8,
          attachedStopOnResting: random() < 0.7,
        }),
        bracketUnreadOf: (o) => unread.has(o.id),
        bracketStopOf: (o) => reserved.get(o.id),
      };
      const ladder = random() < 0.3;
      const legs: EnforcedRiskLeg[] = ladder
        ? [0, 1, 2].map((i) => ({
            price: round(reference + sign * (20 + i * 150)),
            nativeSize: lots(0.001 + random() * 0.05) + (random() < 0.5 ? 0.0004 : 0),
            marketFilled: false,
          }))
        : [{ price: reference, nativeSize: lots(0.001 + random() * (random() < 0.3 ? 5 : 0.2)), marketFilled: true }];
      const options: Options = {
        ...(orders.some((o) => o.id === 'whole') ? { stopOrderId: 'whole' } : {}),
        ...(open && random() < 0.4 ? { liquidationPrice: round(reference + sign * (1_000 + random() * 8_000)) } : {}),
        candidate: {
          side: side === Long ? OrderSide.Buy : OrderSide.Sell,
          ...(hedge ? { positionSide: side } : {}),
        },
      };
      const result = gateOf(book, side, legs, options);
      if (result.auto.kind !== 'price') continue;
      priced++;
      if (result.auto.sentSize < result.auto.requestedSize - 1e-9) sizedDown++;
      expectSentUnchanged(result, `run ${run}`);
    }
    expect(priced).toBeGreaterThan(100);
    expect(sizedDown).toBeGreaterThan(10);
  }, 300_000);
});

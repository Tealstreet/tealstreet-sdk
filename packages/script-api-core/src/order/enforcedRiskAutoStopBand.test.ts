import type { EnforcedRiskBook } from './enforcedRisk';

import { describe, expect, it } from 'vitest';

import { PositionSide } from '@tealstreet/safe-cex/src/types';
import { AUTO_STOP_BAND_HEADROOM, autoStopOpening, autoStopPrice, readEnforcedRiskBudget } from './enforcedRisk';
import { enforcedRiskBook, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';
import { autoStopBandAfterRejection, autoStopPriceBand, tighterAutoStopBand } from './enforcedRiskAutoStopVenues';

/**
 * TEAL-643: a max loss larger than what the position can lose before the venue's stop band put the auto stop at the
 * search floor (0.1), which Bybit refuses, so the position stayed with no stop. The stop is clamped inside the band.
 */

const Long = PositionSide.Long;
const Short = PositionSide.Short;
const TICK = 0.1;

// 0.001 BTC at 60,000 with a 1,000 max loss (1% of 100,000): losing it all long is 60, so no long stop reaches it
const smallPosition = (side: PositionSide, extra: Partial<Parameters<typeof enforcedRiskBook>[0]> = {}) =>
  enforcedRiskBook({ positions: [openPosition(side, 0.001, 60_000)], adjustedBalance: 100_000, ...extra });

const priced = (result: ReturnType<typeof autoStopPrice>) => {
  if (result.kind !== 'price') throw new Error(`expected a price, got ${JSON.stringify(result)}`);
  return result;
};

const committed = (book: EnforcedRiskBook, side: PositionSide, price: number) => {
  const held = {
    ...book,
    orders: [...book.orders, { ...stopOrder(side, price, 0, { id: 'auto' }), symbol: 'BTCUSDT' }],
  };
  const budget = readEnforcedRiskBudget(held, side);
  if (!budget) throw new Error('unread budget');
  return budget;
};

describe('autoStopPrice inside a venue stop band (TEAL-643)', () => {
  it('without a band, a long whose whole value is under the max loss still goes to the search floor', () => {
    expect(priced(autoStopPrice(smallPosition(Long), Long))).toMatchObject({ price: TICK, clampedByVenueBand: false });
  });

  it('clamps a Bybit long to its 10%-of-price floor, with headroom, and says so', () => {
    const book = smallPosition(Long);
    const priceBand = autoStopPriceBand('bybit', book.referencePrice);
    expect(priceBand).toEqual({ floor: 6_000 });
    const result = priced(autoStopPrice(book, Long, { priceBand }));
    expect(result.price).toBeCloseTo(6_000 * (1 + AUTO_STOP_BAND_HEADROOM), 6);
    expect(result).toMatchObject({ clampedByVenueBand: true, clampedByLiquidation: false });
    const budget = committed(book, Long, result.price);
    expect(budget.committedLoss).toBeLessThanOrEqual(budget.maxLoss);
  });

  it("reads each venue's own band: a floor that follows the price, a fixed cap, or none", () => {
    expect(autoStopPriceBand('blofin', 60_000)).toEqual({ ceiling: 100_000_000 });
    for (const venue of ['okx', 'bitget', 'bitunix', 'not-a-venue'])
      expect(autoStopPriceBand(venue, 60_000)).toBeUndefined();
  });

  it("clamps a short under BloFin's fixed 100,000,000 cap where the max loss lies past it", () => {
    // a coin at 2,000,000 whose max loss would put a short's stop at the search's far end (100x)
    const book = enforcedRiskBook({
      positions: [openPosition(Short, 0.001, 2_000_000)],
      referencePrice: 2_000_000,
      adjustedBalance: 100_000_000_000,
    });
    expect(priced(autoStopPrice(book, Short)).price).toBeGreaterThan(100_000_000);
    const result = priced(autoStopPrice(book, Short, { priceBand: autoStopPriceBand('blofin', 2_000_000) }));
    expect(result.price).toBeCloseTo(100_000_000 * (1 - AUTO_STOP_BAND_HEADROOM), 0);
    expect(result.clampedByVenueBand).toBe(true);
  });

  it('clamps a short to a ceiling, a band of a different shape', () => {
    const book = smallPosition(Short);
    const free = priced(autoStopPrice(book, Short));
    // a short can lose its max loss: 1,000 on 0.001 is about 1,000,000 above entry
    expect(free.price).toBeGreaterThan(1_000_000);
    const result = priced(autoStopPrice(book, Short, { priceBand: { ceiling: 120_000 } }));
    expect(result.price).toBeCloseTo(120_000 * (1 - AUTO_STOP_BAND_HEADROOM), 6);
    expect(result.clampedByVenueBand).toBe(true);
    const budget = committed(book, Short, result.price);
    expect(budget.committedLoss).toBeLessThanOrEqual(budget.maxLoss);
  });

  it('leaves a max-loss stop already inside the band alone, for each side', () => {
    for (const side of [Long, Short]) {
      const book = enforcedRiskBook({ positions: [openPosition(side, 0.1, 60_000)] });
      const free = priced(autoStopPrice(book, side));
      const banded = priced(autoStopPrice(book, side, { priceBand: { floor: 6_000, ceiling: 600_000 } }));
      expect(banded).toEqual(free);
      expect(banded.clampedByVenueBand).toBe(false);
    }
  });

  it('keeps a resting clamped stop while the band still takes it, so a moving market does not churn it', () => {
    const placed = 6_300;
    const book = smallPosition(Long, { orders: [stopOrder(Long, placed, 0, { id: 'whole' })] });
    // the market rose 3%: the clamp would now be 6,489, but the stop at 6,300 is still inside the floor of 6,180
    const risen = { ...book, referencePrice: 61_800 };
    const priceBand = autoStopPriceBand('bybit', risen.referencePrice);
    expect(priced(autoStopPrice(risen, Long, { priceBand, stopOrderId: 'whole' })).price).toBe(placed);
    // a rise that leaves it under the floor re-prices it
    const far = { ...book, referencePrice: 66_000 };
    const repriced = priced(
      autoStopPrice(far, Long, { priceBand: autoStopPriceBand('bybit', far.referencePrice), stopOrderId: 'whole' }),
    );
    expect(repriced.price).toBeCloseTo(6_600 * (1 + AUTO_STOP_BAND_HEADROOM), 6);
  });

  it('is unknown where the band leaves no accepted stop past the deepest entry', () => {
    const book = smallPosition(Long, { orders: [limitEntry(Long, 5_000, 0.001)] });
    expect(autoStopPrice(book, Long, { priceBand: { floor: 6_000 } })).toEqual({ kind: 'none', reason: 'unknown' });
  });

  it('prices an opening order inside the band too', () => {
    const book = enforcedRiskBook({ adjustedBalance: 100_000 });
    const legs = [{ price: 60_000, nativeSize: 0.001, marketFilled: true }];
    const result = autoStopOpening(book, Long, legs, { priceBand: { floor: 6_000 } });
    expect(result).toMatchObject({ kind: 'price', clampedByVenueBand: true, sentSize: 0.001 });
  });
});

describe('autoStopBandAfterRejection (TEAL-643)', () => {
  const sentry = 'StopLoss(0):1000 < 10_pcnt of base:451101000';

  it("reads Bybit's band from its refusal, so the retry lands inside it rather than at the refused price", () => {
    const band = autoStopBandAfterRejection({ isLong: true, rejectedPrice: 0.1, reference: 45_115.8, message: sentry });
    expect(band?.floor).toBeCloseTo(4_511.01, 6);
    const book = smallPosition(Long, { referencePrice: 45_115.8 });
    const retry = priced(autoStopPrice(book, Long, { priceBand: band }));
    expect(retry.price).not.toBe(0.1);
    expect(retry.price).toBeGreaterThanOrEqual(band?.floor ?? Infinity);
    expect(retry.clampedByVenueBand).toBe(true);
  });

  it('never answers a price the venue refused, across repeated refusals of either side', () => {
    for (const isLong of [true, false]) {
      const side = isLong ? Long : Short;
      const book = smallPosition(side);
      const refused = new Set<number>();
      let priceBand: ReturnType<typeof autoStopBandAfterRejection>;
      for (let i = 0; i < 6; i++) {
        const { price } = priced(autoStopPrice(book, side, { priceBand }));
        expect(refused.has(price)).toBe(false);
        refused.add(price);
        const next = autoStopBandAfterRejection({
          isLong,
          rejectedPrice: price,
          reference: book.referencePrice,
          message: 'trigger price out of range',
          band: priceBand,
        });
        // learning stops once the stop is within half the market of it: the host backs off from there
        if (next === undefined) break;
        priceBand = next;
      }
      expect(refused.size).toBeGreaterThan(1);
    }
  });

  it('never tightens past half the market on a refusal it cannot read, and ignores refusals that name no band', () => {
    const args = { isLong: true, reference: 60_000, message: 'StopLoss price is too low' };
    expect(autoStopBandAfterRejection({ ...args, rejectedPrice: 0.1 })?.floor).toBe(30_000);
    expect(autoStopBandAfterRejection({ ...args, rejectedPrice: 30_000 })).toBeUndefined();
    expect(
      autoStopBandAfterRejection({ ...args, rejectedPrice: 0.1, message: 'insufficient available balance' }),
    ).toBeUndefined();
    expect(
      autoStopBandAfterRejection({
        isLong: false,
        rejectedPrice: 1_000_000,
        reference: 60_000,
        message: 'trigger price exceeds the limit',
      })?.ceiling,
    ).toBeCloseTo(530_000, 6);
  });

  it('keeps the tighter of a learned band and the declared one', () => {
    expect(tighterAutoStopBand({ floor: 6_000 }, { floor: 4_000, ceiling: 90_000 })).toEqual({
      floor: 6_000,
      ceiling: 90_000,
    });
    expect(tighterAutoStopBand(undefined, undefined)).toBeUndefined();
  });
});

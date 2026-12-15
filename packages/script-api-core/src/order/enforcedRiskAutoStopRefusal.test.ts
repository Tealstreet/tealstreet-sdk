import { describe, expect, it } from 'vitest';

import { AUTO_STOP_MAX_ADVERSE_MOVE_BPS } from './enforcedRisk';
import { autoStopMoveAfterRefusal, autoStopRefusedForDistance } from './enforcedRiskAutoStopRefusal';

const REFERENCE = 60_000;
// the price #4323's 75% band sends
const LONG_AT_BAND = REFERENCE * 0.25;
const SHORT_AT_BAND = REFERENCE * 1.75;

describe('autoStopMoveAfterRefusal (TEAL-643)', () => {
  it("reads Bybit's bound for the side the refusal names, and nothing for the other side", () => {
    // Sentry F9H's text: a long's stop under 10% of base
    const long = 'StopLoss(0):1000 < 10_pcnt of base:451101000';
    // the 75% band is already inside a 10% floor: nothing nearer to learn, and the band never loosens
    expect(autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message: long })).toBeUndefined();
    expect(
      autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message: 'StopLoss(0):1 < 30_pcnt of base:6' }),
    ).toBeCloseTo(7_000 * 0.9, 6);
    const short = 'StopLoss(1500000000):1050000000 > 150_pcnt of base:600000000';
    expect(
      autoStopMoveAfterRefusal({ isLong: false, reference: REFERENCE, message: short, rejectedPrice: SHORT_AT_BAND }),
    ).toBeCloseTo(5_000 * 0.9, 6);
    // the direction must match the side: a long never learns a short's ceiling, nor a short a long's floor
    expect(autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message: short })).toBeUndefined();
    expect(
      autoStopMoveAfterRefusal({ isLong: false, reference: REFERENCE, message: 'StopLoss(0):1 < 50_pcnt of base:6' }),
    ).toBeUndefined();
  });

  it('takes a named bound from the refusal alone; a refused price inside that bound was not the one refused', () => {
    const message = 'StopLoss(1500000000):1050000000 > 150_pcnt of base:600000000';
    for (const rejectedPrice of [undefined, 10_000_000])
      expect(autoStopMoveAfterRefusal({ isLong: false, reference: REFERENCE, message, rejectedPrice })).toBeCloseTo(
        4_500,
        6,
      );
    // a stale or misattributed price teaches nothing rather than a band past the market
    expect(
      autoStopMoveAfterRefusal({ isLong: false, reference: REFERENCE, message, rejectedPrice: 70_000 }),
    ).toBeUndefined();
  });

  it("reads Hyperliquid's stated distance", () => {
    const message = 'Order price cannot be more than 60% away from the reference price';
    expect(
      autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message, rejectedPrice: LONG_AT_BAND }),
    ).toBeCloseTo(5_400, 6);
  });

  it('halves a distance refusal that names no bound, never nearer than a 25% move, and needs the refused price', () => {
    const message = 'Order price is not within the price limit';
    expect(
      autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message, rejectedPrice: LONG_AT_BAND }),
    ).toBeCloseTo(AUTO_STOP_MAX_ADVERSE_MOVE_BPS / 2, 6);
    expect(
      autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message, rejectedPrice: REFERENCE * 0.7 }),
    ).toBe(2_500);
    // at the floor already: nothing nearer, so the caller backs off
    expect(
      autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message, rejectedPrice: REFERENCE * 0.75 }),
    ).toBeUndefined();
    expect(autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message })).toBeUndefined();
  });

  it('learns nothing from refusals that are not about distance (review of #4324)', () => {
    for (const message of [
      'Trigger order count exceeds limit',
      'price precision exceeds limit',
      'The order price is lower than the liquidation price',
      'Insufficient balance',
      'Order quantity exceeds the price limit for this size',
    ])
      expect(
        autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message, rejectedPrice: LONG_AT_BAND }),
        message,
      ).toBeUndefined();
  });

  it('names a distance refusal even when it teaches nothing nearer, and nothing else', () => {
    expect(autoStopRefusedForDistance('StopLoss(0):1000 < 10_pcnt of base:451101000')).toBe(true);
    expect(autoStopRefusedForDistance('Order price cannot be more than 80% away from the reference price')).toBe(true);
    expect(autoStopRefusedForDistance('Order price is not within the price limit')).toBe(true);
    expect(autoStopRefusedForDistance('Trigger order count exceeds limit')).toBe(false);
    expect(autoStopRefusedForDistance('Insufficient balance')).toBe(false);
  });

  it('learns nothing from a refused price on the market side of the reference', () => {
    const message = 'Order price is not within the price limit';
    expect(
      autoStopMoveAfterRefusal({ isLong: true, reference: REFERENCE, message, rejectedPrice: 61_000 }),
    ).toBeUndefined();
    expect(
      autoStopMoveAfterRefusal({ isLong: false, reference: REFERENCE, message, rejectedPrice: 59_000 }),
    ).toBeUndefined();
  });

  it('never answers a band at or past the refused price, so repeated refusals always move the stop nearer', () => {
    const message = 'Order price is not within the price limit';
    for (const isLong of [true, false]) {
      let bps: number | undefined;
      const sent: number[] = [];
      for (let i = 0; i < 10; i++) {
        const move = (bps ?? AUTO_STOP_MAX_ADVERSE_MOVE_BPS) / 10_000;
        const price = isLong ? REFERENCE * (1 - move) : REFERENCE * (1 + move);
        expect(sent).not.toContain(price);
        sent.push(price);
        const next = autoStopMoveAfterRefusal({
          isLong,
          reference: REFERENCE,
          message,
          rejectedPrice: price,
          maxAdverseMoveBps: bps,
        });
        if (next === undefined) break;
        expect(next).toBeLessThan(bps ?? AUTO_STOP_MAX_ADVERSE_MOVE_BPS);
        bps = next;
      }
      expect(sent.length).toBeLessThan(10);
    }
  });
});

import type { Market } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import {
  convertFromBaseSizeToNative,
  convertFromNativeSizeToBase,
  convertFromNativeSizeToQuote,
  convertFromQuoteSizeToNative,
} from '@tealstreet/safe-cex/src/utils/sizing';

import { notionalToNativeSize } from './notionalSizing';

const market = (overrides: Partial<Market>): Market =>
  ({ reduceOnlyMarket: false, id: 'X', symbol: 'X', base: '', quote: '', active: true, contractSize: 1, isInverse: false,
    precision: { amount: 1, price: 1 }, limits: { amount: { min: 0, max: 0 }, leverage: { min: 1, max: 1 } }, ...overrides });

describe('notionalToNativeSize', () => {
  it('is notional / price on an ordinary 1:1 linear market', () => {
    expect(notionalToNativeSize(1000, market({}), 50_000)).toBe(0.02);
  });

  it('divides by ctVal on a linear market that publishes one', () => {
    // OKX DOGE-USDT-SWAP: 1000 DOGE per contract. $1000 at $0.10 is 10,000
    // DOGE — which is 10 contracts, not 10,000. Sending the base amount is a
    // 1000x overshoot.
    expect(notionalToNativeSize(1000, market({ contractSize: 1000 }), 0.1)).toBe(10);
  });

  it('divides by ctVal the other way when ctVal is below 1', () => {
    // OKX BTC-USDT-SWAP: 0.01 BTC per contract.
    expect(notionalToNativeSize(1000, market({ contractSize: 0.01 }), 50_000)).toBe(2);
  });

  it('ignores the price entirely on an inverse market', () => {
    // A contract IS a fixed quote amount there, so $1000 of a $100-per-contract
    // inverse market is 10 contracts at any price.
    const inverse = market({ isInverse: true, contractSize: 100 });
    expect(notionalToNativeSize(1000, inverse, 50_000)).toBe(10);
    expect(notionalToNativeSize(1000, inverse, 1)).toBe(10);
  });

  it('treats a missing or zero contractSize as 1', () => {
    expect(notionalToNativeSize(1000, market({ contractSize: 0 }), 50_000)).toBe(0.02);
    expect(notionalToNativeSize(1000, market({ contractSize: undefined }), 50_000)).toBe(0.02);
  });
});

// `contractSize` is what one unit of the order amount is worth, as the engine publishes it
// (TEAL-1113). Every conversion has to agree on it in both directions.
describe('order units, both directions', () => {
  const okxDoge = market({ contractSize: 1000, precision: { amount: 0.01, price: 0.00001 } });
  const okxDogeInverse = market({ contractSize: 10, isInverse: true, precision: { amount: 1, price: 0.00001 } });
  // WEEX BTCUSDT: `contractVal` 0.0001 is the lot, amounts are BTC, so the engine publishes 1.
  const weexBtc = market({ contractSize: 1, precision: { amount: 0.0001, price: 0.1 } });

  it.each([
    ['contracts, linear', okxDoge, 0.1, 1000, 10_000, 10],
    ['contracts, inverse', okxDogeInverse, 0.1, 1000, 10_000, 100],
    ['coin, linear', weexBtc, 50_000, 1000, 0.02, 0.02],
  ])('%s', (_name, row, price, quote, base, native) => {
    expect(notionalToNativeSize(quote, row, price)).toBeCloseTo(native, 10);
    expect(convertFromQuoteSizeToNative(quote, row, price)).toBeCloseTo(native, 10);
    expect(convertFromBaseSizeToNative(base, row, price)).toBeCloseTo(native, 10);
    expect(convertFromNativeSizeToQuote(native, row, price)).toBeCloseTo(quote, 6);
    expect(convertFromNativeSizeToBase(native, row, price)).toBeCloseTo(base, 6);
  });
});

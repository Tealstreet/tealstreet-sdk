import { describe, expect, it } from 'vitest';

import type { Market } from '@tealstreet/safe-cex/src/types';
import {
  isRiskCurrencyQuote,
  pnlInRiskCurrency,
  positionValueInRiskCurrency,
  quoteToRiskCurrency,
  riskCurrencyOf,
  riskToNativeSize,
} from './riskCurrency';

const linear = { symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.1 } } as Market;
const inverse = {
  symbol: 'BTCUSD',
  base: 'BTC',
  quote: 'USD',
  isInverse: true,
  precision: { amount: 1, price: 0.5 },
} as Market;
const quanto = { ...linear, symbol: 'ETHUSD', base: 'ETH', quote: 'USD', info: { isQuanto: true } } as Market;

describe('riskCurrency', () => {
  it('names the currency losses are measured in', () => {
    expect(riskCurrencyOf({ market: linear, balanceInQuote: true })).toBe('USDT');
    expect(riskCurrencyOf({ market: inverse, balanceInQuote: false })).toBe('BTC');
    expect(riskCurrencyOf({ market: inverse, balanceInQuote: true })).toBe('USD');
    expect(riskCurrencyOf({ market: quanto, balanceInQuote: false })).toBe('BTC');
    expect(isRiskCurrencyQuote({ market: linear, balanceInQuote: false })).toBe(true);
    expect(isRiskCurrencyQuote({ market: inverse, balanceInQuote: false })).toBe(false);
  });

  it('prices PnL on linear, coin-margined inverse and quote-held inverse markets', () => {
    expect(pnlInRiskCurrency({ market: linear, balanceInQuote: true }, 0.1, 60_000, 59_000, true)).toBeCloseTo(-100, 9);
    const coin = pnlInRiskCurrency({ market: inverse, balanceInQuote: false }, 60_000, 60_000, 59_000, true);
    expect(coin).toBeCloseTo(60_000 * (1 / 60_000 - 1 / 59_000), 9);
    const quote = pnlInRiskCurrency({ market: inverse, balanceInQuote: true }, 60_000, 60_000, 59_000, true);
    expect(quote).toBeCloseTo(coin * 59_000, 6);
    expect(
      pnlInRiskCurrency({ market: quanto, balanceInQuote: false, btcPrice: 50_000 }, 10, 3_000, 2_900, true),
    ).toBeCloseTo((10 * -100) / 50_000, 9);
  });

  it('values a native size in the risk currency', () => {
    expect(positionValueInRiskCurrency({ market: linear, balanceInQuote: true }, 0.1, 60_000)).toBe(6_000);
    expect(positionValueInRiskCurrency({ market: inverse, balanceInQuote: false }, 60_000, 60_000)).toBe(1);
    expect(positionValueInRiskCurrency({ market: inverse, balanceInQuote: true }, 60_000, 60_000)).toBe(60_000);
  });

  it('converts a quote amount at the given price only when losses are in coin', () => {
    expect(quoteToRiskCurrency({ market: linear, balanceInQuote: true }, 300, 59_000)).toBe(300);
    expect(quoteToRiskCurrency({ market: inverse, balanceInQuote: true }, 300, 59_000)).toBe(300);
    expect(quoteToRiskCurrency({ market: inverse, balanceInQuote: false }, 300, 60_000)).toBe(0.005);
    expect(quoteToRiskCurrency({ market: quanto, balanceInQuote: false, btcPrice: 50_000 }, 300, 3_000)).toBe(0.006);
  });

  it('sizes from risk, with a quote amount on a coin-margined market valued at the stop', () => {
    expect(riskToNativeSize({ market: linear, balanceInQuote: true }, 100, 60_000, 59_000)).toBe(0.1);
    const coinRisk = riskToNativeSize({ market: inverse, balanceInQuote: false }, 0.005, 60_000, 59_000);
    expect(coinRisk).toBe(Math.floor(0.005 / (1 / 59_000 - 1 / 60_000)));
    // the riskInQuote option is exactly the quote-held branch
    expect(
      riskToNativeSize({ market: inverse, balanceInQuote: false }, 300, 60_000, 59_000, { riskInQuote: true }),
    ).toBe(riskToNativeSize({ market: inverse, balanceInQuote: true }, 300, 60_000, 59_000));
  });

  it('sizes nothing when entry and stop leave no loss distance', () => {
    expect(riskToNativeSize({ market: linear, balanceInQuote: true }, 100, 60_000, 60_000)).toBe(0);
    expect(riskToNativeSize({ market: inverse, balanceInQuote: false }, 0.01, 60_000, 60_000)).toBe(0);
    expect(riskToNativeSize({ market: linear, balanceInQuote: true }, 100, NaN, 59_000)).toBe(0);
    expect(riskToNativeSize({ market: linear, balanceInQuote: true }, 100, 60_000, 59_000)).toBe(0.1);
  });

  it('sizes nothing when distinct inverse prices have equal reciprocals', () => {
    const [entry, stop] = [60000.00000000001, 60000.000000000015];
    expect(entry).not.toBe(stop);
    expect(1 / entry).toBe(1 / stop);
    for (const balanceInQuote of [false, true]) {
      expect(riskToNativeSize({ market: inverse, balanceInQuote }, 0.01, entry, stop)).toBe(0);
    }
    expect(riskToNativeSize({ market: inverse, balanceInQuote: false }, 300, entry, stop, { riskInQuote: true })).toBe(
      0,
    );
  });

  it('sizes a quanto market only with a BTC price', () => {
    for (const btcPrice of [undefined, 0, NaN]) {
      expect(riskToNativeSize({ market: quanto, balanceInQuote: false, btcPrice }, 0.005, 3_000, 2_900)).toBe(0);
    }
    expect(
      riskToNativeSize({ market: quanto, balanceInQuote: false, btcPrice: 50_000 }, 0.005, 3_000, 2_900),
    ).toBeGreaterThan(0);
  });
});

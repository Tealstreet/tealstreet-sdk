import type { DeriveInstrument } from '../reference/derive/derive.types';

import { describe, expect, it } from 'vitest';

import { subaccountId } from '../reference/derive/derive.api';
import {
  deriveCandleWindow,
  emptyDeriveTicker,
  mapDeriveCandle,
  mapDeriveMarket,
  mapDeriveTicker,
} from '../reference/derive/derive.public';

// Live mainnet v3 payloads, 2026-12-02.
const instrument: DeriveInstrument = {
  instrument_type: 'perp',
  instrument_name: 'ETH-PERP',
  is_active: true,
  base_currency: 'ETH',
  quote_currency: 'USDC',
  tick_size: '0.01',
  amount_step: '0.001',
  minimum_amount: '0.1',
  maximum_amount: '10000',
  maker_fee_rate: '0.0001',
  taker_fee_rate: '0.0003',
  base_fee: '0.01',
  base_asset_address: '0xAf65752C4643E25C02F693f9D4FE19cF23a095E3',
  base_asset_sub_id: '0',
  perp_details: { srm_perp_margin_requirements: { im_perp_req: '0.066', max_leverage: '15.15' } },
};
const slim = {
  t: 1796221963877,
  a: '1669.58',
  b: '1669.57',
  f: '0.000012500',
  I: '1669.61',
  M: '1669',
  stats: { c: '3409.306', v: '5712189.964', oi: '16133.661', p: '-0.018' },
};

describe('Derive public payload mapping', () => {
  it('maps a v3 perp instrument to one USDC-quoted market', () => {
    expect(mapDeriveMarket(instrument)).toEqual({
      reduceOnlyMarket: true,
      id: 'ETH-PERP',
      symbol: 'ETHUSDC',
      base: 'ETH',
      quote: 'USDC',
      active: true,
      precision: { amount: 0.001, price: 0.01 },
      limits: { amount: { min: 0.1, max: 10000 }, leverage: { min: 1, max: 15.15 } },
      contractSize: 1,
      isExpiring: false,
      isInverse: false,
      isSpot: false,
      isPerpetual: true,
      takerFee: 0.0003,
      makerFee: 0.0001,
    });
  });

  it('excludes risk-universe suffixed, non-perp and untradable rows', () => {
    expect(mapDeriveMarket({ ...instrument, instrument_name: 'ETH-PERP-42' })).toBeUndefined();
    expect(mapDeriveMarket({ ...instrument, instrument_type: 'erc20' })).toBeUndefined();
    expect(mapDeriveMarket({ ...instrument, tick_size: '0' })).toBeUndefined();
    expect(mapDeriveMarket({ ...instrument, minimum_amount: null })).toBeUndefined();
  });

  it('derives max leverage from the initial margin when the cap is absent', () => {
    const market = mapDeriveMarket({
      ...instrument,
      perp_details: { srm_perp_margin_requirements: { im_perp_req: '0.05' } },
    });
    expect(market?.limits.leverage.max).toBe(20);
    expect(mapDeriveMarket({ ...instrument, perp_details: null })?.limits.leverage.max).toBe(1);
  });

  it('maps the slim ticker with mark as last, fractional change and next hourly funding', () => {
    const ticker = mapDeriveTicker(emptyDeriveTicker(mapDeriveMarket(instrument)!), slim);
    expect(ticker).toEqual({
      id: 'ETH-PERP',
      symbol: 'ETHUSDC',
      bid: 1669.57,
      ask: 1669.58,
      last: 1669,
      mark: 1669,
      index: 1669.61,
      percentage: -1.7999999999999998,
      openInterest: 16133.661,
      fundingRate: 0.0000125,
      fundingTime: 1796223600000,
      volume: 3409.306,
      quoteVolume: 5712189.964,
    });
  });

  it('keeps previous values for absent fields and zeroes null funding', () => {
    const seeded = mapDeriveTicker(emptyDeriveTicker(mapDeriveMarket(instrument)!), slim);
    const update = mapDeriveTicker(seeded, { b: '1670', f: null });
    expect(update).toMatchObject({ bid: 1670, ask: 1669.58, mark: 1669, fundingRate: 0, fundingTime: 1796223600000 });
  });

  it('keeps candle timestamps in seconds and volume in contracts', () => {
    expect(
      mapDeriveCandle({
        timestamp: 1796214780,
        open_price: '1682.05',
        high_price: '1683',
        low_price: '1681',
        close_price: '1682.5',
        volume_contracts: '0.384',
      }),
    ).toEqual({ timestamp: 1796214780, open: 1682.05, high: 1683, low: 1681, close: 1682.5, volume: 0.384 });
  });

  // The Rust venue's `candle_window_period_and_seconds` vector: same window, same body.
  it('reads candle ranges in milliseconds and sends Derive seconds', () => {
    expect(deriveCandleWindow(60, 0, { to: 1_796_220_000_000, limit: 2 })).toEqual({
      start_timestamp: 1_796_219_880,
      end_timestamp: 1_796_220_000,
    });
    expect(deriveCandleWindow(60, 1_796_220_000_500, { from: 1_796_219_880_999 })).toEqual({
      start_timestamp: 1_796_219_880,
      end_timestamp: 1_796_220_000,
    });
    expect(deriveCandleWindow(60, 1_796_220_000_000, {})?.start_timestamp).toBe(1_796_220_000 - 500 * 60);
    expect(deriveCandleWindow(60, 0, { from: 2, to: 1 })).toBeUndefined();
  });
});

describe('Derive account options', () => {
  it('reads the subaccount as a numeric ID and refuses what native construction refuses', () => {
    for (const blank of [undefined, '', '  ']) expect(subaccountId(blank)).toBeUndefined();
    expect(subaccountId(' 42 ')).toBe(42);
    for (const invalid of ['main', '1.5', '0x10', '-1', '1e3'])
      expect(() => subaccountId(invalid)).toThrow('Derive subaccount must be its numeric ID');
  });
});

import { describe, expect, it } from 'vitest';

import {
  ambiguousChainError,
  buildOptionChain,
  BYBIT_ACCOUNT_GREEK_UNITS,
  BYBIT_GREEK_UNITS,
  BYBIT_POSITION_GREEK_UNITS,
  mapBybitCoinGreeks,
  mapBybitPositionGreeks,
  mapBybitOptionInstrument,
  mapBybitOptionTicker,
  optionChains,
} from './reference/bybit/bybit.options';

// Recorded from api.bybit.com on 2026-10-14.
const CALL = {
  symbolId: 386790,
  symbol: 'BTC-6NOV26-84000-C-USDT',
  status: 'Trading',
  baseCoin: 'BTC',
  quoteCoin: 'USDT',
  settleCoin: 'USDT',
  optionsType: 'Call',
  launchTime: '1788508800000',
  deliveryTime: '1793952000000',
  deliveryFeeRate: '0.00015',
  priceFilter: { minPrice: '5', maxPrice: '1110000', tickSize: '5' },
  lotSizeFilter: { maxOrderQty: '500', minOrderQty: '0.01', qtyStep: '0.01' },
  displayName: 'BTCUSDT-6NOV26-84000-C',
};

const CALL_TICKER = {
  symbol: 'BTC-6NOV26-84000-C-USDT',
  bid1Price: '2865',
  bid1Iv: '0.3464',
  ask1Price: '2895',
  ask1Iv: '0.3499',
  markPrice: '2896.98093401',
  indexPrice: '83535.24461644',
  markIv: '0.3498',
  underlyingPrice: '83893.59726138',
  delta: '0.51221163',
  gamma: '0.00005401',
  vega: '84.16776555',
  theta: '-63.71913125',
};

const put = { ...CALL, symbol: 'BTC-6NOV26-84000-P-USDT', optionsType: 'Put' };
const later = { ...CALL, symbol: 'BTC-27NOV26-90000-C-USDT', deliveryTime: '1795766400000' };

describe('mapBybitOptionInstrument', () => {
  it('reads strike, right, expiry, premium asset and the price floor', () => {
    const market = mapBybitOptionInstrument(CALL)!;
    expect(market.option).toEqual({
      underlying: 'BTC',
      expiry: 1793952000000,
      strike: 84000,
      right: 'call',
      style: 'european',
      settlement: 'cash',
      premiumAsset: 'USDT',
      settleAsset: 'USDT',
      chain: 'BTCUSDT',
      index: 'BTCUSDT',
      settlementPrice: null,
    });
    expect(market.isInverse).toBe(false);
    expect(market.precision).toEqual({ amount: 0.01, price: 5 });
    expect(market.limits.price).toEqual({ min: 5 });
    expect(market.limits.amount).toEqual({ min: 0.01, max: 500 });
  });

  it('reads a decimal strike written with d', () => {
    expect(mapBybitOptionInstrument({ ...CALL, symbol: 'SOL-6NOV26-112d5-C-USDT' })!.option!.strike).toBe(112.5);
  });

  it.each(['PreLaunch', 'Delivering'])('leaves out a %s instrument', (status) => {
    expect(mapBybitOptionInstrument({ ...CALL, status })).toBeUndefined();
  });
});

describe('mapBybitOptionTicker', () => {
  it('is an ordinary ticker carrying IVs and greeks with their measured convention', () => {
    expect(mapBybitOptionTicker(CALL_TICKER)).toEqual({
      id: CALL_TICKER.symbol,
      symbol: CALL_TICKER.symbol,
      bid: 2865,
      ask: 2895,
      last: 0,
      mark: 2896.98093401,
      index: 83535.24461644,
      percentage: 0,
      openInterest: 0,
      fundingRate: 0,
      fundingTime: 0,
      volume: 0,
      quoteVolume: 0,
      option: {
        markIv: 0.3498,
        bidIv: 0.3464,
        askIv: 0.3499,
        bidSize: null,
        askSize: null,
        underlyingPrice: 83893.59726138,
        forwardPrice: null,
        greeks: {
          delta: 0.51221163,
          gamma: 0.00005401,
          vega: 84.16776555,
          theta: -63.71913125,
          rho: null,
          convention: 'bsQuote',
          units: BYBIT_GREEK_UNITS,
        },
        minPrice: null,
        maxPrice: null,
      },
    });
  });

  it('reads an unpublished value as null, never zero', () => {
    const ticker = mapBybitOptionTicker({ ...CALL_TICKER, delta: '', gamma: '', vega: '', theta: '' });
    expect(ticker.option!.greeks).toBeNull();
    const partial = mapBybitOptionTicker({ ...CALL_TICKER, gamma: '' }).option!.greeks!;
    expect(partial.gamma).toBeNull();
    expect(partial.delta).toBe(0.51221163);
    // Bybit sends "0" for the IV of an empty side.
    expect(mapBybitOptionTicker({ ...CALL_TICKER, bid1Iv: '0', bid1Size: '0' }).option).toMatchObject({
      bidIv: null,
      bidSize: 0,
    });
  });
});

describe('mapBybitPositionGreeks', () => {
  it('keeps whole-position totals unmeasured', () => {
    expect(mapBybitPositionGreeks({ delta: '0.4', gamma: '', vega: '12', theta: '-8' })).toEqual({
      delta: 0.4,
      gamma: null,
      vega: 12,
      theta: -8,
      rho: null,
      convention: 'unmeasured',
      units: BYBIT_POSITION_GREEK_UNITS,
    });
  });
});

describe('buildOptionChain', () => {
  const markets = [later, put, CALL].map((raw) => mapBybitOptionInstrument(raw)!);
  const quotes = [later, put, CALL].map((raw) => mapBybitOptionTicker({ ...CALL_TICKER, symbol: raw.symbol }));

  it('sorts by expiry, then strike, calls first', () => {
    const symbols = buildOptionChain(markets, quotes, { underlying: 'BTC' }).map((r) => r.market.symbol);
    expect(symbols).toEqual([CALL.symbol, put.symbol, later.symbol]);
  });

  it('filters by expiry, right and strike range', () => {
    const rows = buildOptionChain(markets, quotes, {
      underlying: 'BTC',
      expiry: 1793952000000,
      right: 'put',
      strikeMin: 80000,
      strikeMax: 85000,
    });
    expect(rows.map((r) => r.market.symbol)).toEqual([put.symbol]);
  });

  it('drops a market with no quote', () => {
    expect(buildOptionChain(markets, quotes.slice(1), { underlying: 'BTC' })).toHaveLength(2);
  });

  it('lists each chain with its distinct expiries in order', () => {
    expect(optionChains(markets)).toEqual([
      {
        chain: 'BTCUSDT',
        underlying: 'BTC',
        index: 'BTCUSDT',
        premiumAsset: 'USDT',
        settleAsset: 'USDT',
        expiries: [1793952000000, 1795766400000],
      },
    ]);
  });

  it('needs a query to name one of several chains on an underlying', () => {
    const usdc = mapBybitOptionInstrument({
      ...CALL,
      symbol: 'BTC-6NOV26-84000-C',
      quoteCoin: 'USDC',
      settleCoin: 'USDC',
    })!;
    const both = [...markets, usdc];
    expect(optionChains(both).map((c) => c.chain)).toEqual(['BTCUSDC', 'BTCUSDT']);
    expect(ambiguousChainError(markets, { underlying: 'BTC' })).toBeUndefined();
    expect(ambiguousChainError(both, { underlying: 'BTC' })?.message).toMatch(/BTCUSDC, BTCUSDT/);
    expect(ambiguousChainError(both, { underlying: 'BTC', chain: 'BTCUSDC' })).toBeUndefined();
    const quote = mapBybitOptionTicker({ ...CALL_TICKER, symbol: usdc.symbol });
    expect(
      buildOptionChain(both, [...quotes, quote], { underlying: 'BTC', chain: 'BTCUSDC' }).map((r) => r.market.symbol),
    ).toEqual([usdc.symbol]);
  });
});

describe('mapBybitCoinGreeks', () => {
  it('maps the account totals for one coin', () => {
    expect(
      mapBybitCoinGreeks({
        baseCoin: 'BTC',
        totalDelta: '-0.1',
        totalGamma: '0.0001',
        totalVega: '12',
        totalTheta: '-3',
      }),
    ).toEqual({
      underlying: 'BTC',
      delta: -0.1,
      gamma: 0.0001,
      vega: 12,
      theta: -3,
      rho: null,
      convention: 'unmeasured',
      units: BYBIT_ACCOUNT_GREEK_UNITS,
    });
  });
});

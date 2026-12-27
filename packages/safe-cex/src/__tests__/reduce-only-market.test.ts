import { describe, expect, it } from 'vitest';

import { reduceOnlyMarket } from '../exchanges/base';
import manifest from '../exchanges/rust/capabilityManifest.json';

const supported = [
  'bingx',
  'apexomni',
  'asterdex',
  'backpack',
  'binance',
  'binanceinverse',
  'binancepm',
  'bitget',
  'bitgetinverse',
  'bitgetusdc',
  'bitunix',
  'blofin',
  'bybit',
  'bybitdemo',
  'bybitinverse',
  'cryptocom',
  'derive',
  'grvt',
  'hyperliquid',
  'kodiakfi',
  'kraken',
  'kucoin',
  'lighter',
  'lighter-robinhood',
  'mexc',
  'mode',
  'okx',
  'okxdemo',
  'okxeu',
  'okxeudemo',
  'paper',
  'paradex',
  'phemex',
  'what',
  'woo',
  'woofi',
];
const unsupported = [
  'binanceoptions',
  'binancespot',
  'bitrue',
  'bybitspot',
  'coinbase',
  'coinbasespot',
  'hyperliquidspot',
  'hyrotrader',
  'krakenspot',
  'kucoinspot',
  'okxdemospot',
  'okxspot',
];

describe('reduce-only MARKET metadata', () => {
  it('pins every generated venue value without assuming support for new venues', () => {
    expect(Object.keys(manifest).sort()).toEqual([...supported, ...unsupported].sort());
    for (const name of supported) expect(manifest[name as keyof typeof manifest].reduceOnlyMarket, name).toBe(true);
    for (const name of unsupported) expect(manifest[name as keyof typeof manifest].reduceOnlyMarket, name).toBe(false);
  });

  it('requires positive evidence in each market, including mixed catalogues', () => {
    expect(reduceOnlyMarket(undefined)).toBe(false);
    expect(reduceOnlyMarket({})).toBe(false);
    expect(reduceOnlyMarket({ isSpot: true, reduceOnlyMarket: false })).toBe(false);
    expect(reduceOnlyMarket({ reduceOnlyMarket: true })).toBe(true);
  });
});

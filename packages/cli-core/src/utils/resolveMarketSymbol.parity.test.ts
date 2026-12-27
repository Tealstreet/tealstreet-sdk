import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import type { ExchangeName } from '@tealstreet/safe-cex/src/types';
import { isResolveRefusal, type MarketFacts, resolveMarket } from '@tealstreet/safe-cex/src/utils/symbolResolver';
import { describe, expect, it } from 'vitest';

import { marketRefusal, resolveMarketSymbol } from './resolveMarketSymbol';

// The CLI (and the webhook listener, whose `{{ticker}}` lands in the same commands) reads symbols
// only through safe-cex `resolveMarket` (TEAL-582). These tables hold it to that: the shared
// resolver fixture, then real listings from every venue.
const read = (path: string) => JSON.parse(readFileSync(resolve(__dirname, path), 'utf8'));
const fixture = read('../../../../sdk-rs/symbols/tests/fixtures/symbol-resolution.json');
const samples: Record<string, { id: string; symbol: string; base: string; quote: string }[]> = read(
  '../../../safe-cex/src/utils/__testdata__/market-samples.json',
);

const exchangeOf = (name: string, markets: readonly MarketFacts[]) =>
  ({
    name,
    store: { markets, tickers: markets.map((m) => ({ symbol: m.symbol, quoteVolume: m.volume24h })) },
  }) as never;

const sampleMarkets = (exchange: string): MarketFacts[] =>
  samples[exchange].map(({ id, symbol, base, quote }) => ({ id, symbol, base, quote, active: true }));

// Rows the resolver answers with a stand-in: another venue, product or quote than the typed one, or
// one of several listings that fit. An order would trade it, so the CLI refuses with the choices, as
// the command bar does (NX `command-core`, TEAL-581, pins the same rows).
const REFUSED_STAND_INS = [
  'bybit BINANCE:BTCUSDT.P (BTCUSDT)',
  'bybit BINANCE:BTCUSDC.P (BTCPERP)',
  'bybit BTC-PERP (BTCUSDT)',
  'bybit XBTUSD (BTCUSDT)',
  'bybit BINANCE:1000PEPEUSDT.P (1000PEPEUSDT)',
  'bybitspot BINANCE:BTCUSDT.P (BTCUSDT)',
  'binance BYBIT:BTCPERP (BTCUSDC)',
  'binance OKX:BTC-USDT-SWAP (BTCUSDT)',
  'binance KRAKEN:PF_XBTUSD (BTCUSDT)',
  'binance HYPERLIQUID:kPEPE-PERP (1000PEPEUSDT)',
  'hyperliquid BTCUSDT (BTC-PERP)',
  'hyperliquid BINANCE:BTCUSDT.P (BTC-PERP)',
  'hyperliquid BINANCE:1000PEPEUSDT.P (KPEPE-PERP)',
  'hyperliquid KAITOUSDT (KAITO-PERP)',
  'kraken BINANCE:BTCUSDT.P (PF_XBTUSD)',
  'coinbase BINANCE:BTCUSDT.P (BTC_USDC-PERPETUAL)',
  'lighter BINANCE:BTCUSDT.P (BTC)',
  'lighter BINANCE:1000PEPEUSDT.P (1000PEPE)',
  'derive BINANCE:BTCUSDT.P (BTCUSDC)',
  'backpack BINANCE:1000PEPEUSDT.P (kPEPE_USDC_PERP)',
  'cryptocom BTCUSDT (BTCUSD-PERP)',
  'binance BTC (BTCUSDT)',
  'krakenspot BINANCE:BTCUSDT (XBT/USDT)',
  'krakenspot BINANCE:DOGEUSDT (XDG/USD)',
  'bybit FX:EURUSD (EURUSDUSDT)',
  'bybit HYPERLIQUID:KPEPEUSDC.P (1000PEPEUSDT)',
  'binancespot T/USD (TUSDT)',
  'binancespot T-USD (TUSDT)',
  'binancespot KRAKEN:TUSD (TUSDT)',
  'krakenspot KUCOIN:UUSDT (U/USD)',
  'binance BTC/USD (BTCUSDT)',
  'bybit OKX:BTCUSD_UM (BTCUSDT)',
  'lighter EURUSDT (EURUSD)',
  'lighter BYBIT:EURUSDT.P (EURUSD)',
  'lighter HYPERLIQUID:SAMSUNGUSDC.P (SAMSUNGUSD)',
  'bybit BTCUSDT (BTCPERP)',
  'bybit BYBIT:BTCUSDT.P (BTCPERP)',
  'lighter M87USDC (M87)',
];

describe('CLI symbols match the shared safe-cex resolver', () => {
  it('answers every fixture row as resolveMarket does, or refuses with that market among the choices', () => {
    expect(fixture.resolve.length).toBeGreaterThan(100);
    const refused: string[] = [];
    for (const row of fixture.resolve) {
      const markets: MarketFacts[] = fixture.marketSets[row.markets];
      const hit = resolveMarket(row.input, row.exchange, markets, 'USDT');
      const expected = isResolveRefusal(hit) ? undefined : markets[hit.index].symbol;
      if (row.defaultQuote === 'USDT') expect(expected ?? null, JSON.stringify(row)).toBe(row.symbol);
      const exchange = exchangeOf(row.exchange, markets);
      const answer = resolveMarketSymbol(exchange, row.input);
      if (answer === undefined && expected !== undefined) {
        expect(marketRefusal(exchange, row.input), JSON.stringify(row)).toContain(expected);
        refused.push(`${row.exchange} ${row.input} (${expected})`);
      } else expect(answer, JSON.stringify(row)).toBe(expected);
    }
    expect(refused.sort()).toEqual([...REFUSED_STAND_INS].sort());
  });

  it('reads every sampled market of every venue from its own symbol', () => {
    const venues = Object.keys(samples);
    expect(venues.length).toBeGreaterThan(40);
    for (const exchange of venues) {
      const markets = sampleMarkets(exchange);
      for (const market of markets) {
        expect(resolveMarketSymbol(exchangeOf(exchange, markets), market.symbol), `${exchange} ${market.symbol}`).toBe(
          market.symbol,
        );
      }
    }
  });

  // [venue, typed, resolves to, before TEAL-582 (null: refused)], over that venue's sampled listings.
  // "Before" is the old symbol gate every order command used (`resolveCompleteMarketSymbol`).
  const VENUES: [ExchangeName, string, string | null, string | null][] = [
    ["binance", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["binance", "BTC/USDT:USDT", "BTCUSDT", null],
    ["binancepm", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["binancepm", "BTC/USDT:USDT", "BTCUSDT", null],
    ["binancespot", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["binancespot", "BTC/USDT", "BTCUSDT", null],
    ["binancespot", "BINANCE:BTCUSDT", "BTCUSDT", null],
    ["binancespot", "sol", "SOLUSDC", null],
    ["apexomni", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["apexomni", "BTC-USDT", "BTCUSDT", null],
    ["asterdex", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["backpack", "BTC_USDC_PERP", "BTC_USDC_PERP", "BTC_USDC_PERP"],
    ["backpack", "btc", "BTC_USDC_PERP", null],
    ["bingx", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["bingx", "BTC-USDT", "BTCUSDT", null],
    ["bingx", "BINGX:BTCUSDT.P", "BTCUSDT", null],
    ["bingx", "ethfi", "ETHFIUSDC", null],
    ["bitget", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["bitget", "BITGET:BTCUSDT.P", "BTCUSDT", null],
    ["bitgetusdc", "BTCPERP", "BTCPERP", "BTCPERP"],
    ["bitgetusdc", "btc", "BTCPERP", null],
    ["bitgetusdc", "BITGET:BTCUSDC.P", "BTCPERP", null],
    ["bitgetinverse", "BTCUSD", "BTCUSD", "BTCUSD"],
    ["bitgetinverse", "btc", "BTCUSD", null],
    ["bitgetinverse", "BITGET:BTCUSD.P", "BTCUSD", null],
    ["bitrue", "E-BTC-USDT", "E-BTC-USDT", "E-BTC-USDT"],
    ["bitrue", "ordi", "E-ORDI-USDC", null],
    ["bitunix", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["bitunix", "BTC/USDT", "BTCUSDT", null],
    ["bitunix", "BITUNIX:BTCUSDT.P", "BTCUSDT", null],
    ["bitunix", "rats", null, "1000RATSUSDT"],
    ["blofin", "BTCUSDC", "BTCUSDC", "BTCUSDC"],
    ["blofin", "BTC-USDC", "BTCUSDC", null],
    ["blofin", "BLOFIN:BTCUSDC.P", "BTCUSDC", null],
    ["bybit", "BTCPERP", "BTCPERP", "BTCPERP"],
    ["bybit", "BYBIT:BTCUSDC.P", "BTCPERP", null],
    ["bybit", "1000bonk", "1000BONKPERP", null],
    ["bybitdemo", "BTCPERP", "BTCPERP", "BTCPERP"],
    ["bybitdemo", "BYBIT:BTCUSDC.P", "BTCPERP", null],
    ["bybitdemo", "1000bonk", "1000BONKPERP", null],
    ["bybitinverse", "BTCUSD", "BTCUSD", "BTCUSD"],
    ["bybitinverse", "btc", "BTCUSD", null],
    ["bybitinverse", "BYBIT:BTCUSD.P", "BTCUSD", null],
    ["bybitspot", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["bybitspot", "BYBIT:BTCUSDT", "BTCUSDT", null],
    ["bybitspot", "sol", "SOLUSDC", null],
    ["coinbase", "BTC_USDC-PERPETUAL", "BTC_USDC-PERPETUAL", "BTC_USDC-PERPETUAL"],
    ["coinbase", "btc", "BTC_USDC-PERPETUAL", null],
    ["coinbase", "COINBASE:BTCUSDC.P", "BTC_USDC-PERPETUAL", null],
    ["coinbasespot", "BTC-USD", "BTC-USD", "BTC-USD"],
    ["coinbasespot", "btc", "BTC-USD", null],
    ["coinbasespot", "COINBASE:BTCUSD", "BTC-USD", null],
    ["cryptocom", "BTCUSD-PERP", "BTCUSD-PERP", "BTCUSD-PERP"],
    ["cryptocom", "btc", "BTCUSD-PERP", null],
    ["cryptocom", "CRYPTOCOM:BTCUSD.P", "BTCUSD-PERP", null],
    ["grvt", "BTC_USDT_PERP", "BTC_USDT_PERP", "BTC_USDT_PERP"],
    ["derive", "BTCUSDC", "BTCUSDC", "BTCUSDC"],
    ["derive", "BTC-PERP", "BTCUSDC", null],
    ["derive", "btc", "BTCUSDC", null],
    ["hyperliquid", "BTC-PERP", "BTC-PERP", "BTC-PERP"],
    ["hyperliquid", "BTC", "BTC-PERP", null],
    ["hyperliquid", "btc", "BTC-PERP", null],
    ["hyperliquid", "HYPERLIQUID:BTCUSDC.P", "BTC-PERP", null],
    ["hyperliquidspot", "PURR/USDC", "PURR/USDC", "PURR/USDC"],
    ["hyperliquidspot", "purr", "PURR/USDC", null],
    ["hyperliquidspot", "HYPERLIQUID:PURRUSDC", "PURR/USDC", null],
    ["kraken", "PF_XBTUSD", "PF_XBTUSD", "PF_XBTUSD"],
    ["kraken", "BTC/USD", "PF_XBTUSD", null],
    ["kraken", "btc", "PF_XBTUSD", null],
    ["kraken", "KRAKEN:BTCUSD.PM", "PF_XBTUSD", null],
    ["kucoin", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["kucoin", "XBTUSDTM", "BTCUSDT", null],
    ["kucoin", "KUCOIN:BTCUSDT.P", "BTCUSDT", null],
    ["kucoinspot", "BTC-USDT", "BTC-USDT", "BTC-USDT"],
    ["kucoinspot", "KUCOIN:BTCUSDT", "BTC-USDT", null],
    ["kucoinspot", "sol", "SOL-USDC", null],
    ["lighter", "VVV", "VVV", "VVV"],
    ["lighter", "69", "VVV", null],
    ["lighter-robinhood", "BTC", "BTC", "BTC"],
    ["lighter-robinhood", "0", "BTC", null],
    ["lighter-robinhood", "BTCUSDG", "BTC", null],
    ["mexc", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["mexc", "BTC_USDT", "BTCUSDT", null],
    ["mexc", "MEXC:BTCUSDT.P", "BTCUSDT", null],
    ["okx", "BTCUSD", "BTCUSD", "BTCUSD"],
    ["okx", "BTC-USD-SWAP", "BTCUSD", null],
    ["okx", "OKX:BTCUSDT.P", "BTCUSDT", null],
    ["paradex", "BTC-USD-PERP", "BTC-USD-PERP", "BTC-USD-PERP"],
    ["paradex", "btc", "BTC-USD-PERP", null],
    ["phemex", "BTCUSDC", "BTCUSDC", "BTCUSDC"],
    ["phemex", "BTC/USDC:USDC", "BTCUSDC", null],
    ["phemex", "1000SHIBUSDT", "U1000SHIBUSDT", null],
    ["phemex", "sol", "SOLUSDC", null],
    ["polymarket", "will-bitcoin-hit-100k-Yes", "will-bitcoin-hit-100k-Yes", "will-bitcoin-hit-100k-Yes"],
    ["polymarket", "token123", "will-bitcoin-hit-100k-Yes", null],
    ["polymarket", "will-bitcoin-hit-100k", null, null],
    ["weex", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["weex", "WEEX:BTCUSDT.P", "BTCUSDT", null],
    ["woo", "BTCUSDT", "BTCUSDT", "BTCUSDT"],
    ["woo", "BTC/USDT:USDT", "BTCUSDT", null],
    ["woofi", "BTCUSDC", "BTCUSDC", "BTCUSDC"],
    ["woofi", "BTC/USDC:USDC", "BTCUSDC", null],
    ["woofi", "btc", "BTCUSDC", null],
    ["kodiakfi", "BTCUSDC", "BTCUSDC", "BTCUSDC"],
    ["kodiakfi", "BTC/USDC:USDC", "BTCUSDC", null],
    ["kodiakfi", "btc", "BTCUSDC", null],
    ["mode", "BTCUSDC", "BTCUSDC", "BTCUSDC"],
    ["mode", "BTC/USDC:USDC", "BTCUSDC", null],
    ["mode", "btc", "BTCUSDC", null],
    ["txflow", "BTC-USDC", "BTC-USDC", "BTC-USDC"],
    ["txflow", "btc", "BTC-USDC", null],
    ["what", "BTCUSDC", "BTCUSDC", "BTCUSDC"],
    ["what", "BTC/USDC:USDC", "BTCUSDC", null],
    ["what", "btc", "BTCUSDC", null],
    ["binanceinverse", "BTCUSD_PERP", "BTCUSD_PERP", "BTCUSD_PERP"],
    ["binanceinverse", "BTC/USD:BTC", "BTCUSD_PERP", null],
    ["binanceinverse", "btc", "BTCUSD_PERP", null],
    ["krakenspot", "XBT/USD", "XBT/USD", "XBT/USD"],
    ["krakenspot", "BTC/USD", "XBT/USD", null],
    ["krakenspot", "KRAKEN:BTCUSD", "XBT/USD", null],
    ["krakenspot", "eth", "ETH/USD", null],
  ];

  it.each(VENUES)('%s: %s → %s (was %s)', (exchange, typed, expected) => {
    expect(resolveMarketSymbol(exchangeOf(exchange, sampleMarkets(exchange)), typed) ?? null).toBe(expected);
  });

  it('covers every venue the samples list', () => {
    expect(new Set(VENUES.map(([exchange]) => exchange))).toEqual(new Set(Object.keys(samples)));
  });
});

import { describe, expect, it } from 'vitest';

import { marketRefusal, resolveMarketSymbol, resolveSharedListSymbol } from './resolveMarketSymbol';

const market = (symbol: string, base: string, quote: string, id = symbol) =>
  ({ id, symbol, base, quote, active: true }) as never;

const venue =
  (name: string) =>
  (markets: unknown[], tickers: unknown[] = []) =>
    ({ name, store: { markets, tickers } }) as never;
const bybit = venue('bybit');

const MARKETS = [
  market('BTCUSDT', 'BTC', 'USDT'),
  market('BTCPERP', 'BTC', 'USDC'),
  market('ETHUSDT', 'ETH', 'USDT'),
  market('ETHFIUSDT', 'ETHFI', 'USDT'),
  market('SUSDT', 'S', 'USDT'),
  market('STOPUSDT', 'STOP', 'USDT'),
];

describe('resolveMarketSymbol', () => {
  it('resolves a bare ticker to the USDT market', () => {
    expect(resolveMarketSymbol(bybit(MARKETS), 'btc')).toBe('BTCUSDT');
    expect(resolveMarketSymbol(bybit(MARKETS), 'ETH')).toBe('ETHUSDT');
  });

  it('keeps an exact symbol as the exchange spells it', () => {
    expect(resolveMarketSymbol(bybit(MARKETS), 'btcusdt')).toBe('BTCUSDT');
    expect(resolveMarketSymbol(bybit(MARKETS), 'BTCUSDC')).toBe('BTCPERP');
  });

  it("reads this venue's TradingView ticker, as a webhook {{ticker}} sends it", () => {
    expect(resolveMarketSymbol(bybit(MARKETS), 'BYBIT:ETHUSDT.P')).toBe('ETHUSDT');
    expect(resolveMarketSymbol(bybit(MARKETS), 'BTCUSDT.P')).toBe('BTCUSDT');
  });

  it.each([
    // [typed, why it is refused]
    [
      'BINANCE:BTCUSDT.P',
      'BINANCE:BTCUSDT.P names BINANCE, but this is a bybit account. It lists BTCUSDT, BTCPERP: type one of these.',
    ],
    [
      'BYBIT:ETHUSDT',
      'BYBIT:ETHUSDT names a spot market, which bybit does not list. It lists ETHUSDT: type ETHUSDT for that market.',
    ],
    ['ETHUSDC', 'bybit does not list ETHUSDC: type ETHUSDT for that market.'],
    ['BTC-PERP', 'BTC-PERP on bybit could be BTCUSDT, BTCPERP: type one of these.'],
  ])('never stands in another venue, product or quote: %s', (typed, refusal) => {
    expect(resolveMarketSymbol(bybit(MARKETS), typed)).toBeUndefined();
    expect(marketRefusal(bybit(MARKETS), typed)).toBe(refusal);
  });

  it('gives no refusal for a market it reads, or text that is no market', () => {
    for (const typed of ['btc', 'BTCUSDC', 'nosuchthing', '$100']) {
      expect(marketRefusal(bybit(MARKETS), typed), typed).toBeUndefined();
    }
    expect(marketRefusal(bybit([]), 'BINANCE:BTCUSDT.P')).toBeUndefined();
  });

  it('keeps a builder DEX to its own markets', () => {
    const hyperliquid = venue('hyperliquid')([
      market('XYZ|NVDA-PERP', 'NVDA', 'USDC', 'xyz:NVDA'),
      market('BTC-PERP', 'BTC', 'USDC', 'BTC'),
      market('XYZ|BTC-PERP', 'BTC', 'USDC', 'xyz:BTC'),
    ]);
    expect(resolveMarketSymbol(hyperliquid, 'xyz:nvda')).toBe('XYZ|NVDA-PERP');
    expect(resolveMarketSymbol(hyperliquid, 'btc')).toBe('BTC-PERP');
    expect(resolveMarketSymbol(hyperliquid, 'flx:nvda')).toBeUndefined();
    expect(marketRefusal(hyperliquid, 'flx:nvda')).toContain('FLX lists no nvda');
  });

  it('never takes a prefix (TEAL-582: SFPUSDT used to resolve to SUSDT)', () => {
    expect(resolveMarketSymbol(bybit(MARKETS), 'SFPUSDT')).toBeUndefined();
    expect(resolveMarketSymbol(bybit(MARKETS), 'ETHFI')).toBe('ETHFIUSDT');
    expect(resolveMarketSymbol(bybit(MARKETS), 'BTCsurprise')).toBeUndefined();
  });

  it('refuses duplicate listings instead of taking the busier', () => {
    const duplicates = [market('BTC-USDT', 'BTC', 'USDT', 'a'), market('BTC_USDT', 'BTC', 'USDT', 'b')];
    const tickers = [
      { symbol: 'BTC-USDT', quoteVolume: 1 },
      { symbol: 'BTC_USDT', quoteVolume: 9 },
    ];
    expect(resolveMarketSymbol(venue('binance')(duplicates, tickers), 'btc')).toBeUndefined();
    expect(marketRefusal(venue('binance')(duplicates, tickers), 'btc')).toContain('BTC_USDT');
  });

  it('lets a preferred (held) market decide only for a bare base', () => {
    const held = (m: { symbol: string }) => m.symbol === 'BTCPERP';
    expect(resolveMarketSymbol(bybit(MARKETS), 'btc', held)).toBe('BTCPERP');
    expect(resolveMarketSymbol(bybit(MARKETS), 'BTCUSDT', held)).toBe('BTCUSDT');
    expect(resolveMarketSymbol(bybit(MARKETS), 'BYBIT:BTCUSDT.P', held)).toBe('BTCUSDT');
    expect(resolveMarketSymbol(bybit(MARKETS), 'eth', held)).toBe('ETHUSDT');
  });

  it('never lets a held dated or inverse contract answer a perp tag or a TradingView ticker', () => {
    const inverse = venue('bybitinverse')([market('BTCUSD', 'BTC', 'USD'), market('BTCUSDH26', 'BTC', 'USD')]);
    const quarterly = (m: { symbol: string }) => m.symbol === 'BTCUSDH26';
    for (const typed of ['BYBIT:BTCUSD.P', 'BTC-PERP', 'BTCPERP', 'BTC-SWAP']) {
      expect(resolveMarketSymbol(inverse, typed, quarterly), typed).toBe('BTCUSD');
    }
    expect(resolveMarketSymbol(inverse, 'BTCUSDT', quarterly)).toBeUndefined();
    // A dated future answers only to its own symbol (TEAL-676), even when it is the one held.
    expect(resolveMarketSymbol(inverse, 'btc', quarterly)).toBe('BTCUSD');
    expect(resolveMarketSymbol(inverse, 'BTCUSDH26', quarterly)).toBe('BTCUSDH26');
  });

  it('prefers a held listing only of the same asset', () => {
    const listed = bybit([market('KASUSDT', 'KAS', 'USDT'), market('1000ASUSDT', '1000AS', 'USDT')]);
    // On the held market alone, the `k` (1000) fallback would read `kas` as 1000AS.
    expect(resolveMarketSymbol(listed, 'kas', (m) => m.symbol === '1000ASUSDT')).toBe('KASUSDT');
  });

  it('gives a shared list the market only when this account names it on its own', () => {
    const hyperliquid = venue('hyperliquid')([market('BTC-PERP', 'BTC', 'USDC', 'BTC')]);
    expect(resolveSharedListSymbol(hyperliquid, 'btc')).toEqual({ symbol: 'BTC-PERP' });
    expect(resolveSharedListSymbol(hyperliquid, 'BTC-PERP')).toEqual({ symbol: 'BTC-PERP' });
    expect(resolveSharedListSymbol(hyperliquid, 'HYPERLIQUID:BTCUSDC.P')).toEqual({ symbol: 'BTC-PERP' });
    // Another venue's spelling, its ticker or a stand-in quote may mean another account's market.
    expect(resolveSharedListSymbol(hyperliquid, 'BTCUSDT')).toEqual({ symbol: 'BTCUSDT', readsAs: 'BTC-PERP' });
    expect(resolveSharedListSymbol(hyperliquid, 'BYBIT:BTCUSDC.P')).toEqual({
      symbol: 'BYBIT:BTCUSDC.P',
      readsAs: 'BTC-PERP',
    });
    expect(resolveSharedListSymbol(bybit(MARKETS), 'BTC/USDT:USDT')).toEqual({
      symbol: 'BTC/USDT:USDT',
      readsAs: 'BTCUSDT',
    });
    expect(resolveSharedListSymbol(bybit(MARKETS), 'BTCUSDC')).toEqual({ symbol: 'BTCUSDC', readsAs: 'BTCPERP' });
    expect(resolveSharedListSymbol(bybit(MARKETS), 'nope')).toEqual({ symbol: 'NOPE' });
    expect(resolveSharedListSymbol(bybit([]), 'btc')).toEqual({ symbol: 'BTC' });
  });

  it('reads a listed base that ends in a quote name whole', () => {
    const spot = venue('binancespot')([
      market('TUSDUSDT', 'TUSD', 'USDT'),
      market('TUSDUSDC', 'TUSD', 'USDC'),
      market('PYUSDUSDT', 'PYUSD', 'USDT'),
    ]);
    expect(resolveSharedListSymbol(spot, 'tusd')).toEqual({ symbol: 'TUSDUSDT' });
    expect(resolveSharedListSymbol(spot, 'pyusd')).toEqual({ symbol: 'PYUSDUSDT' });
    expect(resolveMarketSymbol(spot, 'tusd', (m) => m.symbol === 'TUSDUSDC')).toBe('TUSDUSDC');
    expect(resolveMarketSymbol(spot, 'TUSDUSDT', (m) => m.symbol === 'TUSDUSDC')).toBe('TUSDUSDT');
  });

  it('is undefined when nothing matches', () => {
    expect(resolveMarketSymbol(bybit(MARKETS), 'nosuchthing')).toBeUndefined();
    expect(resolveMarketSymbol(bybit([]), 'btc')).toBeUndefined();
    expect(resolveMarketSymbol(bybit(MARKETS), '  ')).toBeUndefined();
  });
});

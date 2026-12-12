import { afterEach, describe, expect, it, vi } from 'vitest';

import { FrameStore } from '../../store/frameStore';
import { applyReferenceFixture } from '../cutover/referenceFixture';
import { BinanceExchange } from '../reference/binance/binance.exchange';
import { BinancePMExchange } from '../reference/binance/binancepm.exchange';

// The shared public exchange has no keys, so fetchMarkets builds every market
// with leverage.max = 1. An account reading those markets must overlay its own
// brackets, or the leverage slider and setLeverage clamp everything to 1x.
const sharedMarket = () => ({
  reduceOnlyMarket: true,
  id: 'BTC/USDT:USDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 1000 }, leverage: { min: 1, max: 1 } },
});

const sharedSourceWith = (markets: unknown[]) => {
  const sourceStore = new FrameStore();
  applyReferenceFixture(
    sourceStore,
    { markets: markets as any, loaded: { ...sourceStore.loaded, markets: true } },
    sourceStore.markets.map((row) => row.symbol),
  );
  return sourceStore;
};

// Retained protocol producer: encode each account catalogue as SCXF before it
// reaches FrameStore. The removed mutable InProcess provider has no writer role.
const connectToSharedSource = (exchange: BinanceExchange | BinancePMExchange, sourceStore: FrameStore) => {
  const publish = () => {
    const overlay: unknown = Reflect.get(exchange, 'accountMarketOverlay');
    const markets = typeof overlay === 'function' ? overlay(sourceStore.markets) : sourceStore.markets;
    applyReferenceFixture(exchange.store, { markets, loaded: { markets: true } });
  };
  const dispose = sourceStore.subscribe('markets', publish);
  publish();
  return { publish, dispose };
};

const variants = [
  {
    name: 'binance',
    create: () => new BinanceExchange('binance', { key: 'test-key', secret: 'test-secret' }, new FrameStore()),
    bracketClient: (ex: any) => ex.xhr,
  },
  {
    name: 'binancepm',
    create: () => new BinancePMExchange('binancepm', { key: 'test-key', secret: 'test-secret' }, new FrameStore()),
    bracketClient: (ex: any) => ex.papiXhr,
  },
] as const;

describe.each(variants)('$name account on a shared public exchange', ({ create, bracketClient }) => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  const mockBrackets = (exchange: any) =>
    vi.spyOn(bracketClient(exchange), 'get').mockResolvedValue({
      data: [{ symbol: 'BTCUSDT', brackets: [{ bracket: 1, initialLeverage: 20 }] }],
    } as any);

  it("overlays the account's bracket max leverage without mutating the shared markets", async () => {
    const exchange = create();
    mockBrackets(exchange);
    const shared = sharedMarket();
    const sourceStore = sharedSourceWith([shared]);
    const producer = connectToSharedSource(exchange, sourceStore);

    await (exchange as any).loadAccountMaxLeverage();
    producer.publish();

    expect(exchange.store.markets[0].limits.leverage.max).toBe(20);
    expect(shared.limits.leverage.max).toBe(1);

    applyReferenceFixture(
      sourceStore,
      { markets: [sharedMarket()] as any },
      sourceStore.markets.map((row) => row.symbol),
    );

    expect(exchange.store.markets[0].limits.leverage.max).toBe(20);
  });

  // start() loads brackets before connecting: the hosted store delta ignores
  // nested fields, so the very first markets the account holds must be adapted.
  it('seeds already-adapted markets when brackets load before the provider connects', async () => {
    const exchange = create();
    mockBrackets(exchange);
    await (exchange as any).loadAccountMaxLeverage();

    connectToSharedSource(exchange, sharedSourceWith([sharedMarket()]));

    expect(exchange.store.markets[0].limits.leverage.max).toBe(20);
  });

  it('start() loads brackets before initialising external public data', async () => {
    const exchange: any = create();
    exchange.options.externalPublicData = { type: 'in-process', source: {} };
    const calls: string[] = [];
    exchange.loadAccountMaxLeverage = async () => {
      calls.push('brackets');
    };
    vi.spyOn(exchange, 'initExternalPublicData').mockImplementation(async () => {
      calls.push('init');
      throw new Error('stop');
    });

    await expect(exchange.start()).rejects.toThrow('stop');

    expect(calls).toEqual(['brackets', 'init']);
  });
});

import type { Transport } from '@tealstreet/safe-cex-wasm/host';

import { afterEach, expect, it, vi } from 'vitest';

import { downSizeReduceOrder } from '../../../script-api-core/src/order/downSizeReduceOrder';
import { roundPercentageCloseSize } from '../../../script-api-core/src/order/orderPricing';
import { loadNodeEngine } from '../exchanges/rust/loadNodeEngine';
import { RustEngineExchange, setRustEngineTransport, setWasmEngineLoader } from '../exchanges/rust/rust.exchange';
import { FrameStore } from '../store/frameStore';
import { LogSeverity, OrderSide, OrderType } from '../types';
import { nativePositionSize } from '../utils/nativePositionSize';
import { convertFromNativeSizeToQuote, convertFromQuoteSizeToNative } from '../utils/sizing';
import { prepareRecordedHttp } from './support/managedHttp';

vi.mock('../exchanges/rust/betaVenues', async (importOriginal) => {
  const { retainedRustPolicy } = await import('./reference/retainedRustPolicy');
  return retainedRustPolicy(await importOriginal<typeof import('../exchanges/rust/betaVenues')>());
});

const running: RustEngineExchange[] = [];
afterEach(() => {
  running.splice(0).forEach((exchange) => exchange.dispose());
  vi.restoreAllMocks();
});

// Documented WEEX shapes, delivered through the real native engine and host.
// No synthetic SDK frames, store writes or live requests supply the answer.
const setup = async (publicDataOnly = false, positions: unknown[] = []) => {
  const requests: string[] = [];
  const placed: Array<Record<string, unknown>> = [];
  const state = { scopedReads: 0, malformed: false };
  const config = (leverage: number) =>
    JSON.stringify([
      {
        symbol: 'BTCUSDT',
        marginType: 'CROSSED',
        separatedType: 'COMBINED',
        crossLeverage: String(leverage),
        isolatedLongLeverage: '10',
        isolatedShortLeverage: '15',
      },
    ]);
  const transport: Transport = {
    // Identity and leverage reads are managed; route preparation precedes signing.
    prepareHttp: prepareRecordedHttp,
    now: () => Date.now(),
    connect: (_url, handlers) => {
      setTimeout(handlers.onOpen, 0);
      return { send: () => {}, close: () => {} };
    },
    request: async ({ url, body: sent }) => {
      requests.push(url);
      const parsed = new URL(url);
      const name = parsed.pathname.split('/').pop();
      let body: string;
      switch (name) {
        case 'exchangeInfo':
          body = JSON.stringify({
            symbols: [
              {
                symbol: 'BTCUSDT',
                baseAsset: 'BTC',
                quoteAsset: 'USDT',
                marginAsset: 'USDT',
                pricePrecision: 1,
                quantityPrecision: 6,
                contractVal: 0.0001,
                minOrderSize: 0.0001,
                maxOrderSize: 10000,
                maxLeverage: 408,
              },
            ],
          });
          break;
        case '24hr':
          body = '[{"symbol":"BTCUSDT","lastPrice":"90000"}]';
          break;
        case 'bookTicker':
          body = '[{"symbol":"BTCUSDT","bidPrice":"89999","askPrice":"90001"}]';
          break;
        case 'accountConfig':
          body = '{"dualSidePosition":false,"canTrade":true}';
          break;
        case 'symbolConfig':
          if (parsed.searchParams.has('symbol')) {
            expect(parsed.searchParams.get('symbol')).toBe('BTCUSDT');
            state.scopedReads++;
            body = state.malformed ? '{malformed' : config(40 + state.scopedReads);
          } else body = config(20);
          break;
        case 'balance':
        case 'openOrders':
        case 'openAlgoOrders':
          body = '[]';
          break;
        case 'allPosition':
          body = JSON.stringify(positions);
          break;
        case 'order':
          placed.push(JSON.parse(sent!));
          body = '{"code":-2019,"msg":"Margin is insufficient."}';
          break;
        case 'batchOrders':
          placed.push(...JSON.parse(sent!).batchOrders);
          body = '{"code":-2019,"msg":"Margin is insufficient."}';
          break;
        default:
          throw new Error(`Unexpected WEEX metadata fixture request: ${url}`);
      }
      return { status: 200, headers: '', body: new TextEncoder().encode(body) };
    },
    setTimeout: (fn, ms) => setTimeout(fn, ms),
    clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
  };
  setWasmEngineLoader(loadNodeEngine);
  setRustEngineTransport(() => transport);
  const exchange = new RustEngineExchange(
    'weex',
    {
      key: publicDataOnly ? '' : 'fixture-key',
      secret: publicDataOnly ? '' : 'fixture-secret',
      passphrase: publicDataOnly ? '' : 'fixture-passphrase',
      publicDataOnly,
    },
    new FrameStore(),
  );
  running.push(exchange);
  await exchange.start();
  return { exchange, requests, placed, state };
};

it('refreshes cached WEEX rails for a flat symbol on every metadata hook and explicit read', async () => {
  const { exchange, state } = await setup();
  expect(exchange.store.positions).toEqual([]);
  expect(exchange.store.fetchedLeverage.BTCUSDT).toMatchObject({ buyLeverage: 20, sellLeverage: 20 });
  for (const leverage of [41, 42]) {
    await exchange.updateSymbolMetadata('BTCUSDT');
    expect(exchange.store.fetchedLeverage.BTCUSDT).toMatchObject({ buyLeverage: leverage, sellLeverage: leverage });
  }
  await expect(exchange.fetchLeverageForSymbol('BTCUSDT')).resolves.toMatchObject({
    buyLeverage: 43,
    sellLeverage: 43,
  });
  expect(state.scopedReads).toBe(3);
});

it('sizes a dollar order in coin whatever contractVal the catalogue names (TEAL-1113)', async () => {
  const { exchange } = await setup(true);
  const market = exchange.store.markets.find(({ symbol }) => symbol === 'BTCUSDT')!;
  expect(market.contractSize).toBe(1);
  expect(convertFromQuoteSizeToNative(900, market, 90_000)).toBe(0.01);
  expect(convertFromNativeSizeToQuote(0.01, market, 90_000)).toBe(900);
});

it('puts a $1,000 order on the wire as 0.0111 BTC (TEAL-1126)', async () => {
  const { exchange, placed } = await setup();
  const market = exchange.store.markets.find(({ symbol }) => symbol === 'BTCUSDT')!;
  const price = 90_000;
  const amount = convertFromQuoteSizeToNative(1000, market, price);
  await expect(
    exchange.placeOrder({ symbol: 'BTCUSDT', type: OrderType.Limit, side: OrderSide.Buy, amount, price }),
  ).rejects.toThrow();
  expect(placed).toEqual([expect.objectContaining({ symbol: 'BTCUSDT', quantity: '0.0111', price: '90000' })]);
});

it.each([
  { percent: 100, quantity: '0.02' },
  { percent: 50, quantity: '0.01' },
])('closes $percent percent of a 0.02 BTC position as $quantity BTC (TEAL-1126)', async ({ percent, quantity }) => {
  const { exchange, placed } = await setup(false, [
    { symbol: 'BTCUSDT', side: 'LONG', size: '0.02', openValue: '1800', leverage: '20' },
  ]);
  const { store } = exchange;
  const market = store.markets.find(({ symbol }) => symbol === 'BTCUSDT')!;
  await vi.waitFor(() => expect(store.positions).toHaveLength(1));
  const size = nativePositionSize(store.positions[0], market);
  const close = downSizeReduceOrder(
    market,
    {
      symbol: 'BTCUSDT',
      type: OrderType.Market,
      side: OrderSide.Sell,
      amount: roundPercentageCloseSize(size, percent, market, 'weex'),
      reduceOnly: true,
    },
    store.positions,
    store.orders,
    90_000,
    { exchangeName: 'weex' },
  );
  await expect(exchange.placeOrder(close)).rejects.toThrow();
  expect(placed).toEqual([expect.objectContaining({ symbol: 'BTCUSDT', side: 'SELL', quantity })]);
});

it('warns on malformed WEEX metadata without replacing the last good rails', async () => {
  const { exchange, state } = await setup();
  const logs = vi.fn();
  exchange.on('log', logs);
  state.malformed = true;
  await exchange.updateSymbolMetadata('BTCUSDT');
  expect(logs).toHaveBeenCalledWith(expect.stringContaining('invalid WEEX symbol configuration'), LogSeverity.Warning);
  expect(exchange.store.fetchedLeverage.BTCUSDT).toMatchObject({ buyLeverage: 20, sellLeverage: 20 });
  state.malformed = false;
  await exchange.updateSymbolMetadata('BTCUSDT');
  expect(exchange.store.fetchedLeverage.BTCUSDT).toMatchObject({ buyLeverage: 42, sellLeverage: 42 });
});

it('keeps public-only WEEX metadata free of private requests', async () => {
  const { exchange, requests, state } = await setup(true);
  await exchange.updateSymbolMetadata('BTCUSDT');
  expect(state.scopedReads).toBe(0);
  expect(requests.some((url) => url.includes('/account/'))).toBe(false);
});

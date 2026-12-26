import type { ExchangeName, Market, PlaceOrderOpts } from '../../types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { isRustVenue, RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { OrderSide, OrderType } from '../../types';
import { nativeFixture } from '../cutover/nativeFixture';
import { adoptEngineCapabilities } from '../fixtures/engineCapabilities';

const MARKET: Market = {
  reduceOnlyMarket: false,
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 10 }, leverage: { min: 1, max: 100 } },
  info: {},
};
const order = (extra: Partial<PlaceOrderOpts> = {}): PlaceOrderOpts => ({
  symbol: MARKET.symbol,
  type: OrderType.Limit,
  side: OrderSide.Buy,
  amount: 1,
  price: 69_000,
  ...extra,
});
const exchanges: RustEngineExchange[] = [];
const setup = (name: ExchangeName, credentials: Record<string, string> = {}) => {
  const store = new FrameStore();
  store.apply(
    nativeFixture(
      { markets: [MARKET] },
      store.markets.map((row) => row.symbol),
    ),
  );
  const exchange = new RustEngineExchange(name, { key: 'fixture', secret: 'fixture', ...credentials }, store);
  const command = vi.fn().mockResolvedValue(['native-order']);
  // Record the actual engine-command boundary without starting any transport.
  Object.assign(exchange, { host: { command: (input: unknown) => command(input), dispose: vi.fn() } });
  adoptEngineCapabilities(exchange);
  vi.spyOn(exchange, 'emitAndLogError').mockImplementation(() => {});
  exchanges.push(exchange);
  return { exchange, command };
};
afterEach(() => exchanges.splice(0).forEach((exchange) => exchange.dispose()));

describe.each([
  ['binance', 36, 'x-s3vFFRQp'],
  ['binancepm', 32, 'x-s3vFFRQp'],
  ['phemex', 40, 'Tealstreet_'],
] as const)('Rust %s caller IDs', (name, limit, prefix) => {
  it('forwards exact bare IDs through both placement entry points, including the length boundary', async () => {
    const { exchange, command } = setup(name);
    const single = order({ clientOrderId: 'bare.id:/A_-' });
    await expect(exchange.placeOrder(single)).resolves.toEqual(['native-order']);
    expect(command).toHaveBeenLastCalledWith({ op: 'placeOrders', orders: [single] });
    const batch = [
      order({ clientOrderId: 'A'.repeat(limit) }),
      order({ type: OrderType.Market, clientOrderId: 'bare-second' }),
    ];
    await expect(exchange.placeOrders(batch)).resolves.toEqual(['native-order']);
    expect(command).toHaveBeenLastCalledWith({ op: 'placeOrders', orders: batch });
    expect(command).toHaveBeenCalledTimes(2);
    expect(single.clientOrderId).toBe('bare.id:/A_-');
    expect(batch[0].clientOrderId).toBe('A'.repeat(limit));
  });

  it('rejects empty and overlong IDs before any engine command, including a later invalid batch item', async () => {
    const { exchange, command } = setup(name);
    for (const clientOrderId of ['', 'a'.repeat(limit + 1)]) {
      await expect(exchange.placeOrder(order({ clientOrderId }))).rejects.toThrow(/clientOrderId must/);
      await expect(
        exchange.placeOrders([order({ clientOrderId: 'valid-first' }), order({ clientOrderId })]),
      ).rejects.toThrow(/clientOrderId must/);
    }
    expect(command).not.toHaveBeenCalled();
  });

  it('rejects duplicate IDs and shapes or sizes that require extra native orders atomically', async () => {
    const { exchange, command } = setup(name);
    await expect(
      exchange.placeOrders([order({ clientOrderId: 'same' }), order({ clientOrderId: 'same' })]),
    ).rejects.toThrow(/duplicated/);
    for (const extra of [{ type: OrderType.StopLoss, triggerPrice: 68_000 }, { stopLoss: 68_000 }, { amount: 11 }]) {
      await expect(
        exchange.placeOrders([
          order({ clientOrderId: 'valid-first' }),
          order({ ...extra, clientOrderId: 'invalid-shape' }),
        ]),
      ).rejects.toThrow(/clientOrderId/);
    }
    expect(command).not.toHaveBeenCalled();
  });

  it('mints the existing broker prefix and forwards it verbatim', async () => {
    const { exchange, command } = setup(name);
    const clientOrderId = exchange.mintClientOrderId(order());
    expect(clientOrderId?.startsWith(prefix)).toBe(true);
    expect(clientOrderId!.length).toBeLessThanOrEqual(limit);
    expect(command).not.toHaveBeenCalled();
    await exchange.placeOrder(order({ clientOrderId }));
    expect(command).toHaveBeenCalledExactlyOnceWith({ op: 'placeOrders', orders: [order({ clientOrderId })] });
  });
});

it('keeps the venue-specific character rules', async () => {
  const phemex = setup('phemex');
  await phemex.exchange.placeOrder(order({ clientOrderId: 'caller ID 漢' }));
  expect(phemex.command).toHaveBeenCalledExactlyOnceWith({
    op: 'placeOrders',
    orders: [order({ clientOrderId: 'caller ID 漢' })],
  });
  for (const name of ['binance', 'binancepm'] as const) {
    const { exchange, command } = setup(name);
    await expect(exchange.placeOrder(order({ clientOrderId: 'caller ID' }))).rejects.toThrow(/clientOrderId must/);
    expect(command).not.toHaveBeenCalled();
  }
});

it('continues rejecting Lighter caller IDs through both placement entry points before any command', async () => {
  const { exchange, command } = setup('lighter');
  await expect(exchange.placeOrder(order({ clientOrderId: 'caller' }))).rejects.toThrow(
    /cannot honor a caller clientOrderId/,
  );
  await expect(exchange.placeOrders([order(), order({ clientOrderId: 'caller' })])).rejects.toThrow(
    /cannot honor a caller clientOrderId/,
  );
  expect(exchange.mintClientOrderId(order())).toBeUndefined();
  expect(command).not.toHaveBeenCalled();
});

describe('Rust spot product selection and inherited capabilities', () => {
  it.each(['hyperliquidspot', 'krakenspot'] as const)(
    '%s retains spot identity and branded history fallbacks',
    async (name) => {
      const { exchange, command } = setup(name);
      expect(isRustVenue(name)).toBe(true);
      expect(exchange.isSpot).toBe(true);
      expect(exchange.capabilities).toMatchObject({
        fillHistory: false,
        orderHistory: false,
        incomeHistory: false,
        incomeRange: false,
      });
      await expect(exchange.fetchHistoricalFills({})).resolves.toEqual([]);
      await expect(exchange.fetchHistoricalOrders()).resolves.toEqual([]);
      await expect(exchange.fetchIncomeHistory()).resolves.toEqual([]);
      await expect(exchange.fetchIncomeHistoryRange(0, 1000)).resolves.toEqual([]);
      expect(command).not.toHaveBeenCalled();
    },
  );

  it('honors the Hyperliquid spot bracket entry cloid and rejects duplicate batch IDs atomically', async () => {
    const { exchange, command } = setup('hyperliquidspot');
    const clientOrderId = `0x${'12'.repeat(16)}`;
    const bracket = order({ clientOrderId, stopLoss: 60_000, takeProfit: 80_000 });
    await expect(exchange.placeOrder(bracket)).resolves.toEqual(['native-order']);
    expect(command).toHaveBeenCalledExactlyOnceWith({ op: 'placeOrders', orders: [bracket] });
    command.mockClear();
    await expect(exchange.placeOrders([order({ clientOrderId }), order({ clientOrderId })])).rejects.toThrow(
      /duplicated/,
    );
    await expect(exchange.placeOrder(order({ clientOrderId: clientOrderId.toUpperCase() }))).rejects.toThrow(
      /clientOrderId/,
    );
    expect(command).not.toHaveBeenCalled();
  });

  it('rejects a Kraken spot caller ID in a later batch row before the engine receives any write', async () => {
    const { exchange, command } = setup('krakenspot');
    await expect(exchange.placeOrders([order(), order({ clientOrderId: 'caller' })])).rejects.toThrow(
      /cannot honor a caller clientOrderId/,
    );
    expect(exchange.mintClientOrderId(order())).toBeUndefined();
    expect(command).not.toHaveBeenCalled();
  });
});

// TEAL-550: these venues send a caller ID on one standalone stop-loss or take-profit, so
// Auto SL can mint and recognise its own stops. Brackets and trailing stops still refuse.
describe.each(['okx', 'okxeu', 'okxdemo', 'okxeudemo', 'bitget', 'bitgetusdc', 'bitgetinverse', 'blofin'] as const)(
  'Rust %s standalone stop caller IDs',
  (name) => {
    const passphrase = { passphrase: 'fixture' };
    const stop = (extra: Partial<PlaceOrderOpts> = {}) =>
      order({ type: OrderType.StopLoss, side: OrderSide.Sell, price: 60_000, reduceOnly: true, ...extra });

    it('mints for a standalone stop or take-profit and forwards it verbatim', async () => {
      const { exchange, command } = setup(name, passphrase);
      // A whole-position stop takes an ID only where the venue never merges it with the other leg.
      const merges = name.startsWith('okx') || name === 'blofin';
      for (const shape of [
        stop(),
        ...(merges ? [] : [stop({ amount: 0 })]),
        stop({ triggerPrice: 60_000 }),
        stop({ type: OrderType.TakeProfit, price: 80_000 }),
      ]) {
        const clientOrderId = exchange.mintClientOrderId(shape);
        expect(clientOrderId).toBeDefined();
        await exchange.placeOrder({ ...shape, clientOrderId });
        expect(command).toHaveBeenLastCalledWith({ op: 'placeOrders', orders: [{ ...shape, clientOrderId }] });
      }
    });

    it('still refuses brackets, trailing stops and a differing trigger before any command', async () => {
      const { exchange, command } = setup(name, passphrase);
      for (const shape of [
        order({ stopLoss: 60_000 }),
        stop({ triggerPrice: 59_000 }),
        stop({ type: OrderType.TrailingStopLoss }),
        stop({ takeProfit: 80_000 }),
      ]) {
        expect(exchange.mintClientOrderId(shape)).toBeUndefined();
        await expect(exchange.placeOrder({ ...shape, clientOrderId: 'tsaslCaller' })).rejects.toThrow(
          /clientOrderId cannot be honored/,
        );
      }
      expect(command).not.toHaveBeenCalled();
    });
  },
);

it('mints a fixed-length Bitget ID that Auto SL can retag in place', () => {
  const { exchange } = setup('bitget', { passphrase: 'fixture' });
  for (let i = 0; i < 500; i += 1) {
    expect(
      exchange.mintClientOrderId(order({ type: OrderType.StopLoss, side: OrderSide.Sell, price: 60_000 })),
    ).toMatch(/^ts[A-Za-z0-9]{30}$/);
    expect(exchange.mintClientOrderId(order())).toMatch(/^ts[A-Za-z0-9]{30}$/);
  }
});

it('marks a Bitget whole-position stop, and Auto SL tagging removes the mark (TEAL-1189)', () => {
  const { exchange } = setup('bitget', { passphrase: 'fixture' });
  const minted = [OrderType.StopLoss, OrderType.TakeProfit].map((type) =>
    exchange.mintClientOrderId(order({ type, side: OrderSide.Sell, price: 60_000, amount: 0 })),
  );
  for (const id of minted) {
    expect(id).toMatch(/^tsfullpos[A-Za-z0-9]{23}$/);
    // As NX and the enforced-risk crate tag it: same length, first five characters replaced.
    expect(`tsasl${id?.slice(5)}`).toMatch(/^tsasl(?!.*fullpos)[A-Za-z0-9]{12,31}$/);
  }
});

// OKX and BloFin merge a whole-position SL and TP into one order and refuse that merge when
// either leg carries a caller ID. Every manual stop asks for a mint, so a whole-position stop
// must get none there, or a full SL would block the full TP placed after it.
it.each(['okx', 'blofin'] as const)('%s mints nothing for a whole-position stop or take-profit', (name) => {
  const { exchange, command } = setup(name, { passphrase: 'fixture' });
  for (const type of [OrderType.StopLoss, OrderType.TakeProfit]) {
    const full = order({ type, side: OrderSide.Sell, price: 60_000, amount: 0 });
    expect(exchange.mintClientOrderId(full)).toBeUndefined();
    expect(exchange.mintClientOrderId({ ...full, amount: 1 })).toBeDefined();
  }
  expect(command).not.toHaveBeenCalled();
});

// A stop's minted ID must not look like the engine's own broker-prefixed IDs, which the
// engine may merge into another full leg; regular orders keep their attributed mints.
it.each([
  ['okx', '4415b2ef965e42BC'],
  ['blofin', 'b3cdedc0a20880ba'],
] as const)('%s mints a ts ID for a stop and its broker ID for a plain order', (name, broker) => {
  const { exchange } = setup(name, { passphrase: 'fixture' });
  for (let i = 0; i < 500; i += 1) {
    for (const type of [OrderType.StopLoss, OrderType.TakeProfit]) {
      const id = exchange.mintClientOrderId(order({ type, side: OrderSide.Sell, price: 60_000 }));
      expect(id).toMatch(/^ts[A-Za-z0-9]{30}$/);
      // OKX reserves `LK` at offset 27 for bracket links.
      if (name === 'okx') expect(id!.slice(27, 29)).not.toBe('LK');
    }
    const plain = exchange.mintClientOrderId(order());
    expect(plain?.startsWith(broker)).toBe(true);
    if (name === 'okx') expect(plain!.slice(27, 29)).not.toBe('LK');
  }
});

describe('Rust Bitrue minted IDs for auto stop loss (TEAL-547)', () => {
  // NX tags an auto stop by rewriting a minted `ts` + 15–34 alphanumerics ID, keeping its length; Bitrue allows 31.
  const stop = order({ type: OrderType.StopLoss, side: OrderSide.Sell, price: 60_000, reduceOnly: true });

  it('mints a fixed-length `ts` alphanumeric ID on reduce-only stops and ordinary orders alike', () => {
    const { exchange } = setup('bitrue');
    for (let i = 0; i < 500; i += 1) {
      for (const shape of [stop, order()]) {
        expect(exchange.mintClientOrderId(shape)).toMatch(/^ts[A-Za-z0-9]{29}$/);
      }
    }
  });

  it('sends a tagged stop ID verbatim and still refuses one over 31 characters before the engine', async () => {
    const { exchange, command } = setup('bitrue');
    const tagged = `tsasl${(exchange.mintClientOrderId(stop) as string).slice(5)}`;
    const placed = { ...stop, clientOrderId: tagged };
    await expect(exchange.placeOrder(placed)).resolves.toEqual(['native-order']);
    expect(command).toHaveBeenCalledExactlyOnceWith({ op: 'placeOrders', orders: [placed] });
    command.mockClear();
    await expect(exchange.placeOrder({ ...stop, clientOrderId: `${tagged}x` })).rejects.toThrow(/clientOrderId must/);
    expect(command).not.toHaveBeenCalled();
  });
});

describe('Rust Coinbase minted IDs carry reduce-only (TEAL-955)', () => {
  // Coinbase stores no reduce-only flag; the engine reads it back from a `tealstreet-ro-` client ID.
  it('mints `tealstreet-ro-` for reduce-only orders, plain IDs otherwise, and none for a close', () => {
    const { exchange } = setup('coinbase');
    expect(exchange.mintClientOrderId(order({ reduceOnly: true }))).toMatch(/^tealstreet-ro-\S+$/);
    // the engine refuses a caller ID on a close and mints its own reduce-only ID
    expect(exchange.mintClientOrderId(order({ type: OrderType.Market, close: true }))).toBeUndefined();
    const plain = exchange.mintClientOrderId(order());
    expect(plain).toMatch(/^tealstreet-/);
    expect(plain).not.toMatch(/^tealstreet-ro-/);
  });

  it('never mints the reduce-only prefix on Coinbase Spot', () => {
    const { exchange } = setup('coinbasespot');
    expect(exchange.mintClientOrderId(order({ reduceOnly: true }))).not.toMatch(/^tealstreet-ro-/);
  });
});

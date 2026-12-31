import type { WasmEngineLike } from '@tealstreet/safe-cex-wasm/host';
import type { WasmEngineModule } from '../../exchanges/rust/rust.exchange';
import type { ExchangeOptions, Market, Order, PlaceOrderOpts } from '../../types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { replacementClientOrderIdOf } from '../../exchanges/clientOrderId';
import { isRustVenue, RustEngineExchange, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { OrderSide, OrderStatus, OrderType } from '../../types';
import { consumerFrame } from '../cutover/consumerFrame';
import { nativeFixture } from '../cutover/nativeFixture';
import { engineCapabilities } from '../fixtures/engineCapabilities';
import { installNativeStartupFrames } from './rust.native-startup.fixtures';

const CLOID = '0x0123456789abcdef0123456789abcdef';
const MARKET: Market = {
  reduceOnlyMarket: false,
  id: 'BTC',
  symbol: 'BTC-PERP',
  base: 'BTC',
  quote: 'USDC',
  active: true,
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001, max: 10 }, leverage: { min: 1, max: 50 } },
  info: {},
};
const ORDER: Order = {
  id: '42',
  symbol: MARKET.symbol,
  type: OrderType.Limit,
  side: OrderSide.Buy,
  status: OrderStatus.Open,
  price: 100,
  amount: 1,
  filled: 0,
  remaining: 1,
  reduceOnly: false,
  clientOrderId: CLOID,
  lastUpdate: 1000,
};
const placement = (overrides: Partial<PlaceOrderOpts> = {}): PlaceOrderOpts => ({
  symbol: MARKET.symbol,
  type: OrderType.Limit,
  side: OrderSide.Buy,
  amount: 1,
  price: 100,
  ...overrides,
});

type ReferralAnswer = { result: unknown } | { error: string };

// Exercise the real JS host's command/result protocol without building WASM.
const fixture = (
  options: Partial<ExchangeOptions> = {},
  referral: () => ReferralAnswer = () => ({ result: 'alreadySet' }),
) => {
  const result = vi.fn((_command: Record<string, unknown>): unknown => []);
  const commands: Array<Record<string, unknown>> = [];
  // Startup's own referral command, kept apart from the per-call commands each test pins.
  const referrals: Array<Record<string, unknown>> = [];
  const noActions = () => '[]';
  const engine: WasmEngineLike = {
    capabilities: () => engineCapabilities('hyperliquid'),
    start: noActions,
    command: (json) => {
      // The caller wait is engine receipt metadata (pinned by the host tests),
      // not part of the native command these regressions compare.
      const { timeoutMs: _wait, ...command } = JSON.parse(json);
      if (command.op === 'setTickerSymbols' || command.op === 'setPollScale') return noActions();
      if (command.op === 'ensureReferrer') {
        referrals.push(command);
        const answer = referral();
        return JSON.stringify([
          'error' in answer
            ? { op: 'done', command: command.command, error: answer.error }
            : { op: 'done', command: command.command, result: JSON.stringify(answer.result) },
        ]);
      }
      commands.push(command);
      return JSON.stringify([{ op: 'done', command: command.command, result: JSON.stringify(result(command)) }]);
    },
    takeFrame: () =>
      new Uint8Array(
        consumerFrame({
          loaded: { markets: true, tickers: true, balance: true, orders: true, positions: true },
        }),
      ),
    snapshotFrame: () => new Uint8Array(),
    wsOpen: noActions,
    wsMessage: noActions,
    wsClose: noActions,
    wsRouteExhausted: noActions,
    httpStart: noActions,
    httpChunk: noActions,
    httpEnd: noActions,
    httpFailed: noActions,
    timer: noActions,
  };
  const construct = vi.fn(function (_venue: string, _options: string, _setup?: string) {
    return engine;
  });
  const load = vi.fn(async () => ({ WasmEngine: construct as unknown as WasmEngineModule['WasmEngine'] }));
  setWasmEngineLoader(load);
  const store = new FrameStore();
  installNativeStartupFrames(engine, store);
  store.apply(
    nativeFixture(
      {
        markets: [MARKET],
        loaded: { markets: true, tickers: true, balance: true, orders: true, positions: true },
      },
      store.markets.map((row) => row.symbol),
    ),
  );
  const exchange = new RustEngineExchange(
    'hyperliquid',
    { key: 'api-wallet', secret: 'private-key', ...options },
    store,
  );
  return { exchange, construct, commands, referrals, result, load };
};

describe('Rust Hyperliquid wrapper', () => {
  const exchanges: RustEngineExchange[] = [];
  const setup = (options: Partial<ExchangeOptions> = {}, referral?: () => ReferralAnswer) => {
    const f = fixture(options, referral);
    exchanges.push(f.exchange);
    return f;
  };
  afterEach(() => {
    exchanges.splice(0).forEach((exchange) => exchange.dispose());
    vi.restoreAllMocks();
  });

  /** The referral retries scheduled so far: `setTimeout` calls at the retry delay. */
  const referralRetries = (timeouts: { mock: { calls: unknown[][] } }) =>
    timeouts.mock.calls.filter((call) => call[1] === 10_000).map((call) => call[0] as () => void);

  it('asks for the referral code at start, again while the engine answers pending, and stops at its answer', async () => {
    const timeouts = vi.spyOn(globalThis, 'setTimeout');
    const answers: ReferralAnswer[] = [{ result: 'pending' }, { result: 'pending' }, { result: 'set' }];
    const { exchange, referrals } = setup({}, () => answers.shift() ?? { result: 'skipped' });
    await exchange.start();
    // Sent as startup completes: a late send would still be missed by the negative tests below.
    expect(referrals).toEqual([{ op: 'ensureReferrer', command: expect.any(Number) }]);
    for (const asked of [2, 3]) {
      await vi.waitFor(() => expect(referralRetries(timeouts)).toHaveLength(asked - 1));
      referralRetries(timeouts).at(-1)!();
      expect(referrals).toHaveLength(asked);
    }
    await Promise.resolve();
    await Promise.resolve();
    expect(referralRetries(timeouts)).toHaveLength(2);
  });

  it('logs one Info line, with no account detail, when every ask answers pending', async () => {
    const timeouts = vi.spyOn(globalThis, 'setTimeout');
    const { exchange, referrals } = setup({}, () => ({ result: 'pending' }));
    const logs = vi.fn();
    exchange.on('log', logs);
    await exchange.start();
    for (let asked = 2; asked <= 30; asked++) {
      await vi.waitFor(() => expect(referralRetries(timeouts)).toHaveLength(asked - 1));
      referralRetries(timeouts).at(-1)!();
    }
    await vi.waitFor(() =>
      expect(logs.mock.calls.filter(([message]) => String(message).includes('referral'))).toHaveLength(1),
    );
    expect(referrals).toHaveLength(30);
    const [[message, severity]] = logs.mock.calls.filter(([text]) => String(text).includes('referral'));
    expect(message).toBe(
      '[hyperliquid] Hyperliquid referral code not set: the account was never quiet long enough to send it',
    );
    expect(severity).toBe('info');
    expect(message).not.toContain('api-wallet');
    expect(referralRetries(timeouts)).toHaveLength(29);
  });

  it('never names a failed referral read as the reason a start timed out', async () => {
    const { exchange } = setup();
    const receive = (exchange as unknown as { receiveEvent: (event: unknown) => void }).receiveEvent;
    receive({
      code: 'request.failed',
      level: 'info',
      message: 'referral read failed',
      fields: { readKind: 'referral' },
    });
    expect(exchange.lastReadFailure).toBeUndefined();
    // Control: any other read is still the reason.
    receive({ code: 'request.failed', level: 'info', message: 'orders read failed', fields: { readKind: 'orders' } });
    expect(exchange.lastReadFailure).toBe('orders read failed');
  });

  it('keeps a refused referral write silent: no error event and no warning', async () => {
    const { exchange, referrals } = setup({}, () => ({
      error: 'Hyperliquid setReferrer rejected: Referrer already set',
    }));
    const errors = vi.fn();
    const warnings = vi.fn();
    exchange.on('error', errors);
    exchange.on('warning', warnings);
    await exchange.start();
    expect(referrals).toHaveLength(1);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(errors).not.toHaveBeenCalled();
    expect(warnings).not.toHaveBeenCalled();
  });

  it.each([
    { name: 'a public-only account', options: { key: '', secret: '', publicDataOnly: true } },
    { name: 'a worker mirror', options: { workerMirror: true } },
  ])('sends no referral command from $name', async ({ options }) => {
    const { exchange, referrals } = setup(options as Partial<ExchangeOptions>);
    await exchange.start().catch(() => undefined);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(referrals).toEqual([]);
  });

  it.each([
    { from: 1_700_000_000.123, to: 1_700_000_001.456 },
    { from: 1_700_000_000_123.9, to: 1_700_000_001_456.9 },
    { from: 1_700_000_000.123, to: 1_700_000_001_456.9 },
  ])('forwards execution ranges as integer milliseconds: %j', async ({ from, to }) => {
    const { exchange, commands } = setup();
    await exchange.start();
    await exchange.fetchHistoricalFills({ symbol: MARKET.symbol, from, to, limit: 7 });
    expect(commands).toEqual([
      expect.objectContaining({
        op: 'fetchFills',
        symbol: MARKET.symbol,
        from: 1_700_000_000_123,
        to: 1_700_000_001_456,
        limit: 7,
      }),
    ]);
  });

  it('registers perps and forwards wallet, vault and builder settings together', async () => {
    expect(isRustVenue('hyperliquid')).toBe(true);
    expect(isRustVenue('hyperliquidspot')).toBe(true);
    const hyperliquidBuilder = { address: '0xbuilder', feeTenthsBps: 30 };
    const { exchange, construct } = setup({
      applicationId: 'master-wallet',
      vault: 'vault-wallet',
      hyperliquidBuilder,
      testnet: true,
    });
    await exchange.start();
    expect(construct).toHaveBeenCalledOnce();
    const [venue, json, capsule] = construct.mock.calls[0];
    expect(venue).toBe('hyperliquid');
    // Public account configuration and private provider material use separate arguments.
    expect(JSON.parse(json)).toMatchObject({
      key: 'api-wallet',
      applicationId: 'master-wallet',
      vault: 'vault-wallet',
      hyperliquidBuilder,
      testnet: true,
      publicDataOnly: false,
      remoteSigning: false,
      enableSpotMarkets: false,
      publicFeed: { mode: 'direct' },
      accountStartup: true,
    });
    expect(JSON.parse(json)).not.toHaveProperty('secret');
    expect(json).not.toContain('private-key');
    expect(exchange.options).not.toHaveProperty('secret');
    expect(JSON.parse(capsule!)).toEqual({ primary: { secret: 'private-key', secretEncoding: 'hex' } });
  });

  it.each([
    { options: { builderFeeExempt: true }, expected: true },
    { options: { builderFeeExempt: false }, expected: false },
    { options: {}, expected: false },
  ])('forwards the one builder-fee switch into the engine JSON: %j', async ({ options, expected }) => {
    const { exchange, construct } = setup({ applicationId: 'master-wallet', ...options });
    await exchange.start();
    const [, json] = construct.mock.calls[0];
    expect(JSON.parse(json).builderFeeExempt).toBe(expected);
  });

  it.each([
    { applicationId: 'master-wallet', key: '', secret: '' },
    { applicationId: 'master-wallet', key: '', secret: 'private-key' },
    { vault: 'vault-wallet', key: '', secret: '' },
    { key: 'legacy-wallet', secret: '' },
  ])('starts identity-based account reads without signing credentials: %j', async (options) => {
    const { exchange, construct } = setup(options);
    await exchange.start();
    expect(exchange.isPublicDataOnly).toBe(false);
    expect(JSON.parse(construct.mock.calls[0][1]).publicDataOnly).toBe(false);
  });

  it('honors explicit public-only mode even with a wallet identity', async () => {
    const { exchange, construct } = setup({ applicationId: 'master-wallet', publicDataOnly: true });
    await exchange.start();
    expect(exchange.isPublicDataOnly).toBe(true);
    expect(JSON.parse(construct.mock.calls[0][1]).publicDataOnly).toBe(true);
  });

  it('forwards the spot opt-in to the perp engine', async () => {
    const { exchange, construct } = setup({ enableSpotMarkets: true });
    await exchange.start();
    const [venue, json] = construct.mock.calls[0];
    expect(venue).toBe('hyperliquid');
    expect(JSON.parse(json).enableSpotMarkets).toBe(true);
  });

  it.each([
    { type: OrderType.StopLoss, triggerPrice: 95 },
    { stopLoss: 95, takeProfit: 110 },
  ])('preserves a caller cloid and trigger/bracket shape: %j', async (shape) => {
    const { exchange, commands, result } = setup();
    await exchange.start();
    result.mockReturnValue(['42']);
    const opts = placement({ ...shape, clientOrderId: CLOID });
    await expect(
      exchange.placeOrderWithClientOrderId(opts as PlaceOrderOpts & { clientOrderId: string }),
    ).resolves.toEqual({ orderIds: ['42'], clientOrderId: CLOID });
    expect(commands).toEqual([{ op: 'placeOrders', orders: [opts], command: expect.any(Number) }]);
  });

  it('rejects a whole batch before issuing any command when a cloid is invalid or repeated', async () => {
    const { exchange, commands } = setup();
    vi.spyOn(exchange, 'emitAndLogError').mockImplementation(() => {});
    await exchange.start();
    await expect(exchange.placeOrders([placement(), placement({ clientOrderId: 'invalid' })])).rejects.toThrow(
      /clientOrderId must/,
    );
    await expect(
      exchange.placeOrders([placement({ clientOrderId: CLOID }), placement({ clientOrderId: CLOID })]),
    ).rejects.toThrow(/duplicated/);
    expect(commands).toEqual([]);
  });

  it.each(['amount', 'price', 'triggerPrice', 'stopLoss', 'takeProfit', 'maxSlippagePct'] as const)(
    'rejects non-finite %s before JSON can erase it from a mixed batch',
    async (field) => {
      const { exchange, commands } = setup();
      vi.spyOn(exchange, 'emitAndLogError').mockImplementation(() => {});
      await exchange.start();
      for (const value of [NaN, Infinity, -Infinity]) {
        await expect(exchange.placeOrders([placement(), placement({ [field]: value })])).rejects.toThrow(
          `${field} must be finite`,
        );
      }
      expect(commands).toEqual([]);
    },
  );

  it.each(['bybitBbo', 'bybitSlippageToleranceTicks'] as const)(
    'rejects unsupported %s controls before issuing a mixed batch command',
    async (field) => {
      const { exchange, commands } = setup();
      vi.spyOn(exchange, 'emitAndLogError').mockImplementation(() => {});
      await exchange.start();
      await expect(exchange.placeOrders([placement(), { ...placement(), [field]: undefined }])).rejects.toThrow(
        'does not support Bybit BBO or TickSize controls',
      );
      expect(commands).toEqual([]);
    },
  );

  it('preserves the replacement cloid on the returned array, including no venue IDs', async () => {
    const { exchange, commands, result } = setup();
    await exchange.start();
    result.mockReturnValue({ orderIds: [], clientOrderId: CLOID });
    const ids = await exchange.updateOrder({ order: ORDER, update: { price: 105 } });
    expect(Array.isArray(ids)).toBe(true);
    expect(ids).toHaveLength(0);
    expect(replacementClientOrderIdOf(ids)).toBe(CLOID);
    expect(commands).toEqual([{ op: 'amendOrder', id: '42', price: 105, command: expect.any(Number) }]);
  });

  it('forwards lookup symbol and cloid and preserves the engine verdict', async () => {
    const { exchange, commands, result } = setup();
    await exchange.start();
    result.mockReturnValue({ found: false, definitive: false });
    await expect(exchange.findOrderByClientOrderId(MARKET.symbol, CLOID)).resolves.toEqual({
      found: false,
      definitive: false,
    });
    result.mockReturnValue({ found: true, order: ORDER });
    await expect(exchange.findOrderByClientOrderId(MARKET.symbol, CLOID)).resolves.toEqual({
      found: true,
      order: ORDER,
    });
    expect(commands.map(({ command: _id, ...command }) => command)).toEqual([
      { op: 'findOrderByClientOrderId', symbol: MARKET.symbol, clientOrderId: CLOID },
      { op: 'findOrderByClientOrderId', symbol: MARKET.symbol, clientOrderId: CLOID },
    ]);
  });
  it.each([undefined, false, true])('forwards explicit fast-depth opt-in %s', async (fast) => {
    const options = { publicDataOnly: true, hyperliquidFastBook: fast };
    const { exchange, construct } = setup(options);
    await exchange.start();
    expect(JSON.parse(construct.mock.calls[0][1]).hyperliquidFastBook).toBe(fast === true);
  });
});

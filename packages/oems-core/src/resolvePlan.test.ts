import { requireArray, requireRecord } from './typeChecks.testHelpers';

import type { OemsContext } from './context.types';
import type { OemsIntent, OemsPlan } from './intent.types';

import type { OemsOverride } from './resolvePlan';

import { OEMS_OPTION_REFUSAL, resolveOemsPlan } from './resolvePlan';

const NOW = 1_700_000_000_000;

/**
 * One fixture book carrying the three cases that break naive arithmetic: a
 * hedged pair on one symbol, an inverse contract, and a spot market.
 */
const context = (over: Partial<OemsContext> = {}): OemsContext => ({
  generatedAt: NOW,
  activeAccount: 'binance-main',
  activeSymbol: 'BTCUSDT',
  activeAccounts: ['binance-main', 'bybit-hedge'],
  accounts: [
    { name: 'binance-main', exchange: 'binance', active: true, testnet: false, connected: true },
    { name: 'bybit-hedge', exchange: 'bybit', active: true, testnet: false, connected: true },
    { name: 'okx-cold', exchange: 'okx', active: false, testnet: false, connected: false },
  ],
  positions: [
    {
      account: 'binance-main',
      id: 'btc-long',
      symbol: 'BTCUSDT',
      side: 'long',
      contracts: 1,
      nativeContracts: 1,
      entryPrice: 60_000,
      markPrice: 62_000,
      notional: 62_000,
      unrealizedPnl: 2_000,
      liquidationPrice: 30_000,
      leverage: 5,
      positionMode: 'one-way',
    },
    {
      account: 'bybit-hedge',
      symbol: 'ETHUSD',
      side: 'long',
      contracts: 100,
      // Inverse: native is notional/contractSize, not the base contract count.
      nativeContracts: 100,
      entryPrice: 3_000,
      markPrice: 3_100,
      notional: 100,
      unrealizedPnl: 1,
      liquidationPrice: 1_500,
      leverage: 10,
      positionMode: 'hedged',
    },
    {
      account: 'bybit-hedge',
      symbol: 'ETHUSD',
      side: 'short',
      contracts: 40,
      nativeContracts: 40,
      entryPrice: 3_200,
      markPrice: 3_100,
      notional: 40,
      unrealizedPnl: 1,
      liquidationPrice: 6_000,
      leverage: 10,
      positionMode: 'hedged',
    },
  ],
  orders: [
    {
      account: 'binance-main',
      id: 'o1',
      symbol: 'BTCUSDT',
      side: 'buy',
      type: 'limit',
      amount: 0.5,
      filled: 0,
      remaining: 0.5,
      nativeRemaining: 0.5,
      price: 58_000,
      reduceOnly: false,
    },
    {
      account: 'binance-main',
      id: 'o2',
      symbol: 'ETHUSDT',
      side: 'sell',
      type: 'limit',
      amount: 2,
      filled: 0,
      remaining: 2,
      nativeRemaining: 2,
      price: 4_000,
      reduceOnly: true,
    },
  ],
  balances: [{ account: 'binance-main', currency: 'USDT', total: 10_000, free: 8_000, used: 2_000, upnl: 2_000 }],
  fatFingerNotional: 100_000,
  markets: [
    {
      symbol: 'BTCUSDT',
      account: 'binance-main',
      lastPrice: 62_000,
      amountStep: 0.001,
      priceStep: 0.1,
      minAmount: 0.001,
      maxAmount: 1_000,
      maxLeverage: 125,
      contractSize: 1,
      isInverse: false,
      isSpot: false,
    },
    {
      symbol: 'ETHUSDT',
      account: 'binance-main',
      lastPrice: 3_100,
      amountStep: 0.01,
      priceStep: 0.01,
      minAmount: 0.01,
      maxAmount: 5_000,
      maxLeverage: 100,
      contractSize: 1,
      isInverse: false,
      isSpot: true,
    },
    {
      symbol: 'ETHUSD',
      account: 'bybit-hedge',
      lastPrice: 3_100,
      amountStep: 1,
      priceStep: 0.05,
      minAmount: 1,
      maxAmount: 100_000,
      maxLeverage: 50,
      contractSize: 1,
      isInverse: true,
      isSpot: false,
    },
  ],
  ...over,
});

const plan = (...steps: OemsIntent[]): OemsPlan => ({ reply: '', steps, reads: [] });
const resolve = (p: OemsPlan, over: Partial<OemsContext> = {}) => resolveOemsPlan(p, context(over), { now: NOW });
const resolveWith = (p: OemsPlan, overrides: readonly OemsOverride[], over: Partial<OemsContext> = {}) =>
  resolveOemsPlan(p, context(over), { now: NOW, overrides });

describe('reduce all my positions by 30%', () => {
  const result = resolve(plan({ kind: 'reduce_positions', scope: {}, percent: 30 }));

  it('produces one reduce-only close per position, both hedged legs included', () => {
    expect(result.rejections).toEqual([]);
    expect(result.commands.map((command) => command.args)).toEqual([
      [{ symbol: 'BTCUSDT', side: 'sell', type: 'market', amount: 0.3, reduceOnly: true }, 'binance-main'],
      [{ symbol: 'ETHUSD', side: 'sell', type: 'market', amount: 30, reduceOnly: true }, 'bybit-hedge'],
      [{ symbol: 'ETHUSD', side: 'buy', type: 'market', amount: 12, reduceOnly: true }, 'bybit-hedge'],
    ]);
  });

  it('closes with a reduce-only market order sized in the venue own units', () => {
    for (const command of result.commands) {
      expect(command.method).toBe('placeOrder');
      expect(Object.keys(requireRecord(command.args[0])).sort()).toEqual([
        'amount',
        'reduceOnly',
        'side',
        'symbol',
        'type',
      ]);
    }
  });

  it('says what will happen in plain terms', () => {
    expect(result.commands[0].preview).toBe('Reduce BTCUSDT long on binance-main by 0.3 of 1 (30%)');
  });
});

describe('reduce_positions guards', () => {
  it('refuses 100% and points at the verb that means it', () => {
    const result = resolve(plan({ kind: 'reduce_positions', scope: {}, percent: 100 }));
    expect(result.commands).toEqual([]);
    expect(result.rejections[0].reason).toMatch(/close_positions/);
  });

  it('refuses a size that rounds below the market minimum', () => {
    // 1% of 1 BTC is 0.01 -> rounds fine, so push the minimum up instead.
    const markets = context().markets.map((market) =>
      market.symbol === 'BTCUSDT' ? { ...market, minAmount: 0.05 } : market,
    );
    const result = resolve(plan({ kind: 'reduce_positions', scope: { symbols: ['BTCUSDT'] }, percent: 1 }), {
      markets,
    });
    expect(result.commands).toEqual([]);
    expect(result.rejections[0].reason).toMatch(/below the 0.05 minimum/);
  });

  it('sizes against nativeContracts, not the base contract count', () => {
    // An OKX-style `contractSize 0.01` market: 5 BTC of position is 500
    // contracts to the venue. Sizing off `contracts` would close a hundredth.
    const positions = context().positions.map((position) =>
      position.symbol === 'BTCUSDT' ? { ...position, contracts: 5, nativeContracts: 500 } : position,
    );
    const markets = context().markets.map((market) =>
      market.symbol === 'BTCUSDT' ? { ...market, contractSize: 0.01, amountStep: 1, minAmount: 1 } : market,
    );
    const result = resolve(plan({ kind: 'reduce_positions', scope: { symbols: ['BTCUSDT'] }, percent: 30 }), {
      positions,
      markets,
    });
    expect(requireRecord(result.commands[0].args[0]).amount).toBe(150);
  });

  it('skips the venue-minimum check where the limit unit is adapter-dependent', () => {
    // `ctVal 100`: OKX reports `min` in base and `max` in native, KuCoin
    // reports both natively. No conversion is right for all of them, so the
    // check is skipped rather than guessed and the venue does the refusing.
    const positions = context().positions.map((position) =>
      position.symbol === 'BTCUSDT' ? { ...position, contracts: 500, nativeContracts: 5 } : position,
    );
    const markets = context().markets.map((market) =>
      market.symbol === 'BTCUSDT'
        ? { ...market, contractSize: 100, amountStep: 1, minAmount: 150, maxAmount: 0 }
        : market,
    );
    const result = resolve(plan({ kind: 'reduce_positions', scope: { symbols: ['BTCUSDT'] }, percent: 40 }), {
      positions,
      markets,
    });
    expect(result.rejections).toEqual([]);
    expect(requireRecord(result.commands[0].args[0]).amount).toBe(2);
  });

  it('refuses a flat position row instead of sending a zero-size close', () => {
    const positions = context().positions.map((position) =>
      position.symbol === 'BTCUSDT' ? { ...position, contracts: 0, nativeContracts: 0 } : position,
    );
    const result = resolve(plan({ kind: 'reduce_positions', scope: { symbols: ['BTCUSDT'] }, percent: 30 }), {
      positions,
    });
    expect(result.commands).toEqual([]);
    expect(result.rejections[0].reason).toMatch(/no size to close/);
  });

  it('says so when nothing matches', () => {
    const result = resolve(plan({ kind: 'reduce_positions', scope: { symbols: ['SOLUSDT'] }, percent: 30 }));
    expect(result.rejections[0].reason).toBe('no open positions match that description');
  });

  it('matches symbols case-insensitively, as the host market lookup does', () => {
    const result = resolve(plan({ kind: 'reduce_positions', scope: { symbols: ['btcusdt'] }, percent: 30 }));
    expect(result.commands).toHaveLength(1);
  });
});

describe('close_positions', () => {
  it('preserves the position id and requested native amount', () => {
    const result = resolve(plan({ kind: 'close_positions', scope: { accounts: ['binance-main'] } }));
    expect(result.commands[0].args).toEqual([
      { id: 'btc-long', symbol: 'BTCUSDT', side: 'long', amount: 1 },
      'binance-main',
    ]);
  });

  it('routes a native multi-unit close through closePosition', () => {
    const positions = context().positions.map((position) =>
      position.symbol === 'BTCUSDT' ? { ...position, contracts: 500, nativeContracts: 5 } : position,
    );
    const markets = context().markets.map((market) =>
      market.symbol === 'BTCUSDT' ? { ...market, contractSize: 100, amountStep: 1, minAmount: 0 } : market,
    );
    const result = resolve(plan({ kind: 'close_positions', scope: { symbols: ['BTCUSDT'] } }), {
      positions,
      markets,
    });
    expect(result.commands[0].method).toBe('closePosition');
    expect(requireRecord(result.commands[0].args[0]).amount).toBe(5);
  });

  it('refuses a close on a symbol with no market row rather than guessing the unit', () => {
    const markets = context().markets.filter((market) => market.symbol !== 'BTCUSDT');
    const result = resolve(plan({ kind: 'close_positions', scope: { symbols: ['BTCUSDT'] } }), { markets });
    expect(result.commands).toEqual([]);
    expect(result.rejections[0].reason).toMatch(/no market data/);
  });

  it('routes both native inverse closes through closePosition', () => {
    const result = resolve(plan({ kind: 'close_positions', scope: { symbols: ['ETHUSD'] } }));
    expect(result.rejections).toEqual([]);
    expect(result.commands.map((command) => command.method)).toEqual(['closePosition', 'closePosition']);
    expect(requireRecord(result.commands[0].args[0]).amount).toBe(100);
  });
});

describe('cancel_orders', () => {
  it('sends one id per order, grouped by account', () => {
    const result = resolve(plan({ kind: 'cancel_orders', scope: {} }));
    expect(result.commands).toHaveLength(1);
    expect(result.commands[0].method).toBe('cancelOrders');
    expect(result.commands[0].args).toEqual([{ ids: ['o1', 'o2'] }, 'binance-main']);
  });

  it('uses the single-order verb for a single order', () => {
    const result = resolve(plan({ kind: 'cancel_orders', scope: { symbols: ['BTCUSDT'] } }));
    expect(result.commands[0].method).toBe('cancelOrder');
    expect(result.commands[0].args).toEqual(['o1', { account: 'binance-main', symbol: 'BTCUSDT' }]);
  });

  it('chunks at the host batch cap', () => {
    const orders = Array.from({ length: 30 }, (_, index) => ({
      account: 'binance-main',
      id: `x${index}`,
      symbol: 'BTCUSDT',
      side: 'buy' as const,
      type: 'limit' as const,
      amount: 1,
      filled: 0,
      remaining: 1,
      nativeRemaining: 1,
      price: 1,
      reduceOnly: false,
    }));
    const result = resolve(plan({ kind: 'cancel_orders', scope: {} }), { orders });
    expect(result.commands).toHaveLength(2);
    expect(requireArray(requireRecord(result.commands[0].args[0]).ids).length).toBe(25);
    expect(requireArray(requireRecord(result.commands[1].args[0]).ids).length).toBe(5);
  });
});

describe('place_order', () => {
  it('puts symbol first and keeps symbol/side out of the options bag', () => {
    const result = resolve(
      plan({
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'buy',
        orderType: 'limit',
        amount: 0.1234,
        price: 61_000.07,
      }),
    );
    expect(result.commands[0].args).toEqual([
      { symbol: 'BTCUSDT', side: 'buy', type: 'limit', amount: 0.123, price: 61_000.1 },
      'binance-main',
    ]);
  });

  it('refuses a limit with no price and a market with one', () => {
    const noPrice = resolve(
      plan({
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'buy',
        orderType: 'limit',
        amount: 1,
      }),
    );
    expect(noPrice.rejections[0].reason).toMatch(/needs a positive price/);

    const pricedMarket = resolve(
      plan({
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'buy',
        orderType: 'market',
        amount: 1,
        price: 100,
      }),
    );
    expect(pricedMarket.rejections[0].reason).toMatch(/cannot carry a price/);
  });

  it('refuses reduce-only on a spot market', () => {
    const result = resolve(
      plan({
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'ETHUSDT',
        side: 'sell',
        orderType: 'market',
        amount: 1,
        reduceOnly: true,
      }),
    );
    expect(result.rejections[0].reason).toMatch(/spot market/);
  });

  it('refuses an account that is switched off or not connected', () => {
    const result = resolve(
      plan({
        kind: 'place_order',
        account: 'okx-cold',
        symbol: 'BTCUSDT',
        side: 'buy',
        orderType: 'market',
        amount: 1,
      }),
    );
    expect(result.rejections[0].reason).toMatch(/switched off/);
  });

  it('refuses an opening order over the fat-finger limit, which the host would throw on', () => {
    const result = resolve(
      plan({
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'buy',
        orderType: 'market',
        amount: 10,
      }),
    );
    expect(result.rejections[0].reason).toMatch(/fat-finger limit/);
  });

  it('refuses a market order it cannot price against the fat-finger limit', () => {
    const base = context();
    const result = resolve(
      plan({
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'buy',
        orderType: 'market',
        amount: 0.001,
      }),
      { markets: base.markets.map((m) => (m.symbol === 'BTCUSDT' ? { ...m, lastPrice: 0 } : m)) },
    );
    expect(result.commands).toHaveLength(0);
    expect(result.rejections[0].reason).toMatch(/no price for BTCUSDT/);
  });

  it('exempts a reduce-only order from fat-finger, as the host does', () => {
    const result = resolve(
      plan({
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'sell',
        orderType: 'market',
        amount: 10,
        reduceOnly: true,
      }),
    );
    expect(result.rejections).toEqual([]);
  });

  it('refuses reduce-only where there is no position to reduce', () => {
    const result = resolve(
      plan({
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'sell',
        orderType: 'market',
        amount: 0.1,
        reduceOnly: true,
      }),
      { positions: [] },
    );
    expect(result.rejections[0].reason).toMatch(/no open BTCUSDT position/);
  });

  it('refuses a symbol with no market row rather than guessing precision', () => {
    const result = resolve(
      plan({
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'SOLUSDT',
        side: 'buy',
        orderType: 'market',
        amount: 1,
      }),
    );
    expect(result.rejections[0].reason).toMatch(/no market data/);
  });
});

describe('place_stop_loss', () => {
  it('places a stop below the market to protect a long', () => {
    const result = resolve(
      plan({
        kind: 'place_stop_loss',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'sell',
        amount: 1,
        price: 58_000,
      }),
    );
    expect(result.commands[0].args).toEqual([
      { symbol: 'BTCUSDT', side: 'sell', type: 'stop_market', amount: 1, price: 58_000, reduceOnly: true },
      'binance-main',
    ]);
  });

  it('refuses a trigger on the wrong side, which would become a take-profit', () => {
    const result = resolve(
      plan({
        kind: 'place_stop_loss',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'sell',
        amount: 1,
        price: 65_000,
      }),
    );
    expect(result.rejections[0].reason).toMatch(/fill immediately/);
  });

  it('refuses a stop with no position to protect', () => {
    const result = resolve(
      plan({
        kind: 'place_stop_loss',
        account: 'binance-main',
        symbol: 'ETHUSDT',
        side: 'sell',
        amount: 1,
        price: 3_000,
      }),
    );
    expect(result.rejections[0].reason).toMatch(/to protect/);
  });
});

describe('amend_order', () => {
  it('refuses a size amend when the native remaining size is unknown', () => {
    const result = resolve(plan({ kind: 'amend_order', account: 'binance-main', orderId: 'o1', amount: 5 }), {
      orders: [{ ...context().orders[0], filled: 4, remaining: 6, nativeRemaining: null }],
    });
    expect(result.commands).toEqual([]);
    expect(result.rejections[0].reason).toMatch(/native remaining size is unknown/);
  });

  it('still allows a price amend when the native remaining size is unknown', () => {
    const result = resolve(plan({ kind: 'amend_order', account: 'binance-main', orderId: 'o1', price: 58_000 }), {
      orders: [{ ...context().orders[0], nativeRemaining: null }],
    });
    expect(result.rejections).toEqual([]);
    expect(result.commands[0].args).toEqual(['o1', { update: { price: 58_000 } }, 'binance-main']);
  });

  it('sends exactly one of price or amount, keyed by id', () => {
    const result = resolve(plan({ kind: 'amend_order', account: 'binance-main', orderId: 'o1', price: 57_999.96 }));
    expect(result.commands[0].args).toEqual(['o1', { update: { price: 58_000 } }, 'binance-main']);
    expect(Object.keys(requireRecord(requireRecord(result.commands[0].args[1]).update))).toEqual(['price']);
  });

  it('sends the engine a total, so the size asked for is what stays open after a part fill', () => {
    const partFilled = { ...context().orders[0], amount: 10, filled: 4, remaining: 6, nativeRemaining: 6 };
    const result = resolve(plan({ kind: 'amend_order', account: 'binance-main', orderId: 'o1', amount: 5 }), {
      orders: [partFilled],
    });
    expect(result.commands[0].args).toEqual(['o1', { update: { amount: 9 } }, 'binance-main']);
    expect(result.commands[0].preview).toMatch(/remaining amount to 5/);
  });

  it('refuses an id the context does not hold', () => {
    const result = resolve(plan({ kind: 'amend_order', account: 'binance-main', orderId: 'nope', amount: 1 }));
    expect(result.rejections[0].reason).toMatch(/no open order nope/);
  });

  describe('the fat-finger limit (TEAL-1167)', () => {
    type Order = OemsContext['orders'][number];
    // Ten contracts at 40, by coins a contract: the limit is in dollars, so each size must be measured in coins.
    const contractSizes = [0.0001, 1, 10, 100];
    const amend = (
      steps: readonly { amount?: number; price?: number }[],
      limit: number,
      {
        contractSize = 1,
        isInverse = false,
        ...row
      }: Partial<Order> & { contractSize?: number; isInverse?: boolean } = {},
    ) => {
      const base = context();
      const coins = 10 * contractSize;
      return resolve(
        plan(
          ...steps.map((step) => ({ kind: 'amend_order' as const, account: 'binance-main', orderId: 'o1', ...step })),
        ),
        {
          fatFingerNotional: limit,
          orders: [{ ...base.orders[0], price: 40, amount: coins, remaining: coins, nativeRemaining: 10, ...row }],
          markets: [{ ...base.markets[0], lastPrice: 40, amountStep: 1, priceStep: 0.01, contractSize, isInverse }],
        },
      );
    };

    it.each(contractSizes)('refuses only a raise past it, at %s coins a contract', (contractSize) => {
      const value = 10 * contractSize * 40;
      for (const step of [{ amount: 12 }, { price: 45 }]) {
        const result = amend([step], value * 1.1, { contractSize });
        expect(result.commands).toEqual([]);
        expect(result.rejections[0].reason).toMatch(/over your .* fat-finger limit/);
      }
      for (const step of [{ amount: 11 }, { price: 43 }]) {
        expect(amend([step], value * 1.1, { contractSize }).rejections).toEqual([]);
      }
      // Already over it: lowering passes, raising does not.
      for (const step of [{ amount: 9 }, { price: 39 }]) {
        expect(amend([step], value * 0.5, { contractSize }).rejections).toEqual([]);
      }
      for (const step of [{ amount: 11 }, { price: 41 }]) {
        expect(amend([step], value * 0.5, { contractSize }).commands).toEqual([]);
      }
    });

    it('counts what has already filled', () => {
      const partFilled = { filled: 4, remaining: 6, nativeRemaining: 6 };
      expect(amend([{ amount: 8 }], 440, partFilled).commands).toEqual([]);
      expect(amend([{ amount: 7 }], 440, partFilled).rejections).toEqual([]);
    });

    it('measures a coin-margined order in dollars a contract, whatever its price', () => {
      const inverse = { contractSize: 100, isInverse: true };
      expect(amend([{ amount: 12 }], 1100, inverse).commands).toEqual([]);
      expect(amend([{ amount: 11 }], 1100, inverse).rejections).toEqual([]);
      expect(amend([{ price: 45 }], 500, inverse).rejections).toEqual([]);
    });

    it.each(['stop_market', 'trailing_stop_market'] as const)(
      'checks the size of an opening %s, not its trigger',
      (type) => {
        expect(amend([{ amount: 12 }], 440, { type }).commands).toEqual([]);
        expect(amend([{ amount: 11 }], 440, { type }).rejections).toEqual([]);
        expect(amend([{ price: 45 }], 1, { type }).rejections).toEqual([]);
      },
    );

    it.each<[string, Partial<Order>]>([
      ['a reduce-only order', { reduceOnly: true }],
      ['a standalone take profit', { type: 'take_profit_market' }],
      ['a stop that can only close', { type: 'stop_market', closesPosition: true }],
    ])('never refuses %s', (_name, row) => {
      for (const step of [{ amount: 12 }, { price: 45 }]) expect(amend([step], 1, row).rejections).toEqual([]);
    });

    it('adds up a size and a price change to one order', () => {
      const raised = amend([{ amount: 11 }, { price: 43 }], 440);
      expect(raised.commands.map((command) => command.step)).toEqual([0]);
      expect(raised.rejections).toEqual([
        { step: 1, kind: 'amend_order', reason: expect.stringMatching(/about 473 notional/) },
      ]);
      // Lowered first, the larger size fits.
      expect(amend([{ price: 30 }, { amount: 14 }], 440).rejections).toEqual([]);
    });

    it('refuses a raise it cannot measure, and checks nothing with the limit off', () => {
      const unknown = { nativeRemaining: null };
      expect(amend([{ price: 45 }], 440, unknown).rejections[0].reason).toMatch(/cannot be checked/);
      expect(amend([{ price: 39 }], 440, unknown).rejections).toEqual([]);
      expect(amend([{ price: 45 }], 0, unknown).rejections).toEqual([]);
    });

    it('adds up two size raises, and judges a step after a refused one on what is left', () => {
      const raised = amend([{ amount: 11 }, { amount: 12 }, { amount: 11 }], 440);
      expect(raised.commands.map((command) => command.step)).toEqual([0, 2]);
      expect(raised.rejections.map((rejection) => rejection.step)).toEqual([1]);
    });

    it('refuses a raise on an order with no price, and counts a conditional order’s', () => {
      expect(amend([{ amount: 11 }], 440, { price: 0 }).rejections[0].reason).toMatch(/price .* is unknown/);
      expect(amend([{ price: 45 }], 440, { type: 'conditional' }).commands).toEqual([]);
    });

    describe('on a stop attached to a resting entry (TEAL-1177)', () => {
      const amendLeg = (
        steps: readonly { orderId?: string; amount?: number; price?: number }[],
        limit: number,
        {
          entry = {},
          leg = {},
          markPrice = 40,
        }: { entry?: Partial<Order>; leg?: Partial<Order>; markPrice?: number } = {},
      ) => {
        const base = context();
        const size = { amount: 10, remaining: 10, nativeRemaining: 10 };
        const row = { ...base.orders[0], ...size, price: 40 };
        return resolve(
          plan(
            ...steps.map((step) => ({ kind: 'amend_order' as const, account: 'binance-main', orderId: 'sl', ...step })),
          ),
          {
            fatFingerNotional: limit,
            orders: [
              { ...row, id: 'entry', ...entry },
              { ...row, id: 'sl', side: 'sell', type: 'stop_market', price: 30, attachedTo: 'entry', ...leg },
            ],
            markets: [{ ...base.markets[0], lastPrice: 40, markPrice, amountStep: 1, priceStep: 0.01 }],
          },
        );
      };
      const small = { amount: 5, remaining: 5, nativeRemaining: 5 };

      it('passes up to its entry’s size and checks it one step above', () => {
        expect(amendLeg([{ amount: 10 }], 1, { leg: small }).rejections).toEqual([]);
        expect(amendLeg([{ amount: 11 }], 1, { leg: small }).rejections[0].reason).toMatch(/about 440 notional/);
        expect(amendLeg([{ amount: 11 }], 440, { leg: small }).rejections).toEqual([]);
      });

      it('holds an attached take profit to the same size, and never its trigger', () => {
        const leg = { ...small, type: 'take_profit_market' as const, price: 50 };
        expect(amendLeg([{ amount: 10 }], 1, { leg }).rejections).toEqual([]);
        expect(amendLeg([{ amount: 11 }], 1, { leg }).rejections[0].reason).toMatch(/about 550 notional/);
        const unknown = { leg, entry: { nativeRemaining: null } };
        expect(amendLeg([{ amount: 6 }], 1, unknown).commands).toEqual([]);
        expect(amendLeg([{ price: 60 }], 1, unknown).rejections).toEqual([]);
        const twice = amendLeg([{ amount: 10 }, { amount: 11 }], 1, { leg });
        expect(twice.commands.map((command) => command.step)).toEqual([0]);
      });

      it('counts what its entry has already filled', () => {
        const entry = { filled: 4, remaining: 6, nativeRemaining: 6 };
        expect(amendLeg([{ amount: 10 }], 1, { entry, leg: small }).rejections).toEqual([]);
        expect(amendLeg([{ amount: 11 }], 1, { entry, leg: small }).commands).toEqual([]);
      });

      it.each<[string, { entry?: Partial<Order>; leg?: Partial<Order> }]>([
        ['has no known price', { entry: { price: 0, amount: 4, remaining: 4, nativeRemaining: 4 } }],
        ['is not in the book', { entry: { id: 'other' } }],
        ['is on another account', { entry: { account: 'bybit-hedge' } }],
      ])('refuses only a raise when its entry %s', (_name, rows) => {
        const withSmallLeg = { ...rows, leg: small };
        expect(amendLeg([{ amount: 6 }], 1_000_000, withSmallLeg).rejections[0].reason).toMatch(/price .* is unknown/);
        expect(amendLeg([{ price: 45 }], 1, withSmallLeg).rejections).toEqual([]);
        expect(amendLeg([{ amount: 4 }], 1, withSmallLeg).rejections).toEqual([]);
      });

      it('checks it like any opening stop when its entry has no known size', () => {
        const rows = { entry: { nativeRemaining: null }, leg: small };
        expect(amendLeg([{ amount: 6 }], 1, rows).commands).toEqual([]);
        expect(amendLeg([{ amount: 6 }], 240, rows).rejections).toEqual([]);
        expect(amendLeg([{ price: 45 }], 1, rows).rejections).toEqual([]);
      });

      it('values it at a sell entry resting above the mark, at the higher of its price now and in the plan', () => {
        const rows = { entry: { side: 'sell' as const, price: 50 }, leg: { ...small, side: 'buy' as const } };
        expect(amendLeg([{ amount: 11 }], 500, rows).rejections[0].reason).toMatch(/about 550 notional/);
        expect(amendLeg([{ amount: 11 }], 550, rows).rejections).toEqual([]);
        const moved = amendLeg([{ orderId: 'entry', price: 60 }, { amount: 11 }], 600, rows);
        expect(moved.rejections[0].reason).toMatch(/about 660 notional/);
        const lowered = amendLeg([{ orderId: 'entry', price: 40 }, { amount: 11 }], 500, rows);
        expect(lowered.commands.map((command) => command.step)).toEqual([0]);
      });

      it('judges the second size edit on the first’s result', () => {
        const twice = amendLeg([{ amount: 10 }, { amount: 11 }], 1, { leg: small });
        expect(twice.commands.map((command) => command.step)).toEqual([0]);
        expect(twice.rejections.map((rejection) => rejection.step)).toEqual([1]);
        // Over the limit but lowered by the first step: the second is a raise again.
        const loweredFirst = amendLeg([{ amount: 11 }, { amount: 12 }], 440, {
          leg: { ...small, amount: 20, remaining: 20, nativeRemaining: 20 },
        });
        expect(loweredFirst.commands.map((command) => command.step)).toEqual([0]);
      });

      it('compares it with the smaller of the entry’s size now and after the plan’s own edits', () => {
        const lowered = amendLeg([{ orderId: 'entry', amount: 6 }, { amount: 8 }], 1, { leg: small });
        expect(lowered.commands.map((command) => command.step)).toEqual([0]);
        const raised = amendLeg([{ orderId: 'entry', amount: 12 }, { amount: 12 }], 480, { leg: small });
        expect(raised.rejections).toEqual([]);
      });

      it('prices a size raise at the mark when its trigger is lower, so moving the trigger first gains nothing', () => {
        const opening = { attachedTo: undefined };
        const cheap = amendLeg([{ price: 1 }, { amount: 50 }, { price: 30 }], 440, { leg: opening });
        expect(cheap.commands.map((command) => command.step)).toEqual([0, 2]);
        expect(cheap.rejections[0].reason).toMatch(/about 2000 notional/);
        expect(amendLeg([{ amount: 11 }], 440, { leg: { ...opening, price: 50 } }).commands).toEqual([]);
      });

      it('falls back to the last price without a mark', () => {
        const opening = { attachedTo: undefined, price: 1 };
        expect(amendLeg([{ amount: 12 }], 440, { leg: opening, markPrice: 0 }).commands).toEqual([]);
        expect(amendLeg([{ amount: 11 }], 440, { leg: opening, markPrice: 0 }).rejections).toEqual([]);
      });
    });

    it('shows the refusal beside the plan’s other order, before anything is sent', () => {
      const result = resolve(
        plan(
          {
            kind: 'place_order',
            account: 'binance-main',
            symbol: 'BTCUSDT',
            side: 'buy',
            orderType: 'limit',
            amount: 0.5,
            price: 58_000,
          },
          { kind: 'amend_order', account: 'binance-main', orderId: 'o1', amount: 2 },
        ),
      );
      expect(result.commands.map((command) => command.method)).toEqual(['placeOrder']);
      expect(result.rejections).toEqual([
        { step: 1, kind: 'amend_order', reason: expect.stringMatching(/over your 100000 fat-finger limit/) },
      ]);
    });
  });
});

describe('set_leverage', () => {
  it('omits the side rather than sending undefined, which would serialise to null', () => {
    const result = resolve(plan({ kind: 'set_leverage', account: 'binance-main', symbol: 'BTCUSDT', leverage: 10 }));
    expect(result.commands[0].args).toEqual(['BTCUSDT', 10, 'binance-main']);
  });

  it('passes the side through when one is named', () => {
    const result = resolve(
      plan({ kind: 'set_leverage', account: 'bybit-hedge', symbol: 'ETHUSD', leverage: 10, side: 'long' }),
    );
    expect(result.commands[0].args).toEqual(['ETHUSD', 10, 'bybit-hedge', 'long']);
  });

  it('refuses spot, over-limit leverage, and an unsided hedged account', () => {
    expect(
      resolve(plan({ kind: 'set_leverage', account: 'binance-main', symbol: 'ETHUSDT', leverage: 5 })).rejections[0]
        .reason,
    ).toMatch(/spot market/);

    expect(
      resolve(plan({ kind: 'set_leverage', account: 'binance-main', symbol: 'BTCUSDT', leverage: 500 })).rejections[0]
        .reason,
    ).toMatch(/at most 125x/);

    expect(
      resolve(plan({ kind: 'set_leverage', account: 'bybit-hedge', symbol: 'ETHUSD', leverage: 5 })).rejections[0]
        .reason,
    ).toMatch(/hedge mode/);
  });
});

describe('staleness', () => {
  it('refuses the whole plan rather than resolving against an old book', () => {
    const result = resolveOemsPlan(plan({ kind: 'reduce_positions', scope: {}, percent: 30 }), context(), {
      now: NOW + 60_000,
    });
    expect(result.commands).toEqual([]);
    expect(result.rejections[0].reason).toMatch(/60s old/);
  });
});

describe('partial resolution', () => {
  it('keeps the steps it can and reports the ones it cannot', () => {
    const result = resolve(
      plan(
        { kind: 'reduce_positions', scope: { accounts: ['binance-main'] }, percent: 30 },
        { kind: 'set_leverage', account: 'binance-main', symbol: 'ETHUSDT', leverage: 5 },
      ),
    );
    expect(result.commands).toHaveLength(1);
    expect(result.rejections).toEqual([
      { step: 1, kind: 'set_leverage', reason: 'ETHUSDT on binance-main is a spot market and has no leverage' },
    ]);
  });
});

/**
 * An override is the number a user typed over the one the model derived. The
 * property under test throughout is that it changes the NUMBER and nothing
 * else: every check that makes a size safe still runs against it.
 */
describe('user overrides', () => {
  const reduce30 = plan({ kind: 'reduce_positions', scope: {}, percent: 30 });

  it('replaces a derived close size with the one the user typed', () => {
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: 0.4 },
    ]);
    expect(result.commands[0].args[0]).toMatchObject({ symbol: 'BTCUSDT', amount: 0.4 });
  });

  it('leaves every other row derived — an override is per order, not per card', () => {
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: 0.4 },
    ]);
    expect(result.commands[1].args[0]).toMatchObject({ symbol: 'ETHUSD', amount: 30 });
    expect(result.commands[2].args[0]).toMatchObject({ symbol: 'ETHUSD', amount: 12 });
  });

  it('matches on side, so one leg of a hedge cannot take the other leg edit', () => {
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'ETHUSD', account: 'bybit-hedge', side: 'buy', amount: 5 },
    ]);
    // The long leg closes with a SELL and is untouched; only the short leg's
    // closing BUY takes the edit.
    expect(result.commands[1].args[0]).toMatchObject({ side: 'sell', amount: 30 });
    expect(result.commands[2].args[0]).toMatchObject({ side: 'buy', amount: 5 });
  });

  it('still clamps an edited close to the position it reduces', () => {
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: 99 },
    ]);
    // The position is 1 contract. Asking for 99 cannot send 99.
    expect(result.commands[0].args[0]).toMatchObject({ amount: 1 });
  });

  it('still rounds an edited size to the lot step', () => {
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: 0.40049 },
    ]);
    expect(result.commands[0].args[0]).toMatchObject({ amount: 0.4 });
  });

  it('still refuses an edited size below the market minimum', () => {
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: 0.0000001 },
    ]);
    expect(result.commands.some((command) => requireRecord(command.args[0]).symbol === 'BTCUSDT')).toBe(false);
    expect(result.rejections.map((rejection) => rejection.reason).join(' ')).toMatch(/minimum|not a size/);
  });

  it('states the number it will send, and drops the percentage it no longer is', () => {
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: 0.4 },
    ]);
    expect(result.commands[0].preview).toContain('0.4');
    expect(result.commands[0].preview).not.toContain('30%');
    // The untouched rows keep theirs.
    expect(result.commands[1].preview).toContain('30%');
  });

  it('still enforces the fat-finger limit on an edited entry', () => {
    const big = plan({
      kind: 'place_order',
      account: 'binance-main',
      symbol: 'BTCUSDT',
      side: 'buy',
      orderType: 'market',
      amount: 0.1,
    });
    // 0.1 @ 62,000 is fine; 10 is 620,000 against a 100,000 limit.
    expect(resolve(big).commands).toHaveLength(1);
    const edited = resolveWith(big, [{ step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'buy', amount: 10 }]);
    expect(edited.commands).toEqual([]);
    expect(edited.rejections[0].reason).toMatch(/fat-finger/);
  });

  it('takes an edited limit price, and rounds it to the tick', () => {
    const limit = plan({
      kind: 'place_order',
      account: 'binance-main',
      symbol: 'BTCUSDT',
      side: 'buy',
      orderType: 'limit',
      amount: 0.1,
      price: 60_000,
    });
    const edited = resolveWith(limit, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'buy', price: 59_000.07 },
    ]);
    expect(edited.commands[0].args[0]).toMatchObject({ price: 59_000.1 });
  });

  it('does not put a price on a market order', () => {
    const market = plan({
      kind: 'place_order',
      account: 'binance-main',
      symbol: 'BTCUSDT',
      side: 'buy',
      orderType: 'market',
      amount: 0.1,
    });
    const edited = resolveWith(market, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'buy', price: 59_000 },
    ]);
    expect(edited.rejections).toEqual([]);
    expect(edited.commands[0].args[0]).not.toHaveProperty('price');
  });

  it('preserves an edited native amount through closePosition', () => {
    const close = plan({ kind: 'close_positions', scope: { symbols: ['BTCUSDT'] } });
    // Both derived and edited closes keep their position address.
    expect(resolve(close).commands[0].method).toBe('closePosition');
    // The explicit native amount remains inside the close hook.
    const edited = resolveWith(close, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: 0.25 },
    ]);
    expect(edited.commands[0].method).toBe('closePosition');
    expect(edited.commands[0].args[0]).toMatchObject({ id: 'btc-long', side: 'long', amount: 0.25 });
  });

  it('edits ONE step, not every step that shares a symbol and side', () => {
    // The collision this key exists to stop: a reduce and a stop on the same
    // symbol, account and side. Keyed on symbol+side alone, editing the reduce
    // silently shrank the stop too and left the rest of the position
    // unprotected.
    const both = plan(
      { kind: 'reduce_positions', scope: { symbols: ['BTCUSDT'] }, percent: 50 },
      {
        kind: 'place_stop_loss',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'sell',
        amount: 0.5,
        price: 55_000,
      },
    );
    const edited = resolveWith(both, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: 0.2 },
    ]);

    expect(edited.commands[0].args[0]).toMatchObject({ amount: 0.2 });
    expect(edited.commands[1].args[0]).toMatchObject({ amount: 0.5 });
  });

  it('stamps every command with the step that produced it', () => {
    const both = plan(
      { kind: 'reduce_positions', scope: { symbols: ['BTCUSDT'] }, percent: 50 },
      { kind: 'set_leverage', account: 'binance-main', symbol: 'BTCUSDT', leverage: 5 },
    );
    expect(resolve(both).commands.map((command) => command.step)).toEqual([0, 1]);
  });

  it('keeps the leg address when editing a hedged close', () => {
    const hedgedLinear = {
      positions: [
        {
          account: 'binance-main',
          symbol: 'BTCUSDT',
          side: 'long' as const,
          contracts: 1,
          nativeContracts: 1,
          entryPrice: 60_000,
          markPrice: 62_000,
          notional: 62_000,
          unrealizedPnl: 0,
          liquidationPrice: 30_000,
          leverage: 5,
          positionMode: 'hedged' as const,
        },
      ],
    };
    const close = plan({ kind: 'close_positions', scope: { symbols: ['BTCUSDT'] } });

    expect(resolve(close, hedgedLinear).commands[0].method).toBe('closePosition');

    const edited = resolveWith(
      close,
      [{ step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: 0.25 }],
      hedgedLinear,
    );
    expect(edited.rejections).toEqual([]);
    expect(edited.commands[0]).toMatchObject({
      method: 'closePosition',
      args: [{ symbol: 'BTCUSDT', side: 'long', amount: 0.25 }, 'binance-main'],
    });
  });

  it.each([Number.POSITIVE_INFINITY, Number.NaN, 0, -1])('ignores a %s size and keeps the derived one', (bad) => {
    // An override never passes through `parseOemsPlan`, so nothing else checks
    // it. `roundToStep(Infinity)` is `Infinity` and `Infinity > 0` passes, and
    // min/max are skipped whenever `contractSize !== 1` — so an unchecked
    // infinity reached the venue on an OKX-shaped market.
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', amount: bad },
    ]);
    expect(result.commands[0].args[0]).toMatchObject({ amount: 0.3 });
  });

  it('refuses a price typed onto a market close rather than dropping it', () => {
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'sell', price: 61_000 },
    ]);
    expect(result.commands.some((command) => command.preview.includes('BTCUSDT'))).toBe(false);
    expect(result.rejections.map((rejection) => rejection.reason).join(' ')).toMatch(/takes no price/);
  });

  it('marks a row editable only where an edit would be honoured', () => {
    // `editable` IS the pencil. Advertising it on a row the resolver would
    // refuse produces an affordance whose only outcome is a rejection.
    const mixed = plan(
      { kind: 'reduce_positions', scope: { symbols: ['BTCUSDT'] }, percent: 30 },
      { kind: 'cancel_orders', scope: {} },
      { kind: 'set_leverage', account: 'binance-main', symbol: 'BTCUSDT', leverage: 5 },
    );
    const result = resolve(mixed);
    const byMethod = Object.fromEntries(result.commands.map((command) => [command.method, command]));

    expect(byMethod.placeOrder.editable).toMatchObject({ symbol: 'BTCUSDT', side: 'sell' });
    // A close takes no price, so it must not offer one.
    expect(byMethod.placeOrder.editable).not.toHaveProperty('price');
    expect(byMethod.setLeverage?.editable).toBeUndefined();
    expect(byMethod.cancelOrders?.editable ?? byMethod.cancelOrder?.editable).toBeUndefined();
  });

  it('offers a native size edit on a hedged close with its leg address', () => {
    const hedgedLinear = {
      positions: [
        {
          account: 'binance-main',
          symbol: 'BTCUSDT',
          side: 'long' as const,
          contracts: 1,
          nativeContracts: 1,
          entryPrice: 60_000,
          markPrice: 62_000,
          notional: 62_000,
          unrealizedPnl: 0,
          liquidationPrice: 30_000,
          leverage: 5,
          positionMode: 'hedged' as const,
        },
      ],
    };
    const result = resolve(plan({ kind: 'close_positions', scope: { symbols: ['BTCUSDT'] } }), hedgedLinear);
    expect(result.commands[0].method).toBe('closePosition');
    expect(result.commands[0].editable).toMatchObject({ amount: 1, side: 'sell' });
  });

  it('reports the EDITED number as the row editable value, so editing twice is idempotent', () => {
    const entry = plan({
      kind: 'place_order',
      account: 'binance-main',
      symbol: 'BTCUSDT',
      side: 'buy',
      orderType: 'limit',
      amount: 0.1,
      price: 60_000,
    });
    const edited = resolveWith(entry, [
      { step: 0, symbol: 'BTCUSDT', account: 'binance-main', side: 'buy', amount: 0.25 },
    ]);
    expect(edited.commands[0].editable).toMatchObject({ amount: 0.25, price: 60_000 });
  });

  it('ignores an override that matches no order', () => {
    const result = resolveWith(reduce30, [
      { step: 0, symbol: 'DOGEUSDT', account: 'binance-main', side: 'sell', amount: 5 },
    ]);
    expect(result.commands.map((command) => requireRecord(command.args[0]).amount)).toEqual([0.3, 30, 12]);
  });
});

describe('unknown native position quantity', () => {
  it.each(['close_positions', 'reduce_positions'] as const)(
    'refuses %s without guessing or using the fast path',
    (kind) => {
      const positions = context().positions.map((p) => ({ ...p, nativeContracts: null }));
      const result = resolve(
        plan({
          kind,
          scope: { symbols: ['BTCUSDT'] },
          ...(kind === 'reduce_positions' ? { percent: 30 } : {}),
        } as OemsIntent),
        { positions },
      );
      expect(result.commands).toEqual([]);
      expect(result.rejections[0].reason).toMatch(/unknown/i);
    },
  );
});

describe('options (TEAL-426)', () => {
  const CALL = 'BTC-27DEC26-100000-C';
  const base = context();
  /** The fixture book plus a long call, an order on it and its market, all flagged. */
  const withOption = (flags: { market?: boolean; position?: boolean; order?: boolean } = {}): Partial<OemsContext> => {
    const { market = true, position = true, order = true } = flags;
    return {
      positions: [
        ...base.positions,
        {
          account: 'binance-main',
          symbol: CALL,
          side: 'long',
          contracts: 2,
          nativeContracts: 2,
          entryPrice: 500,
          markPrice: 600,
          notional: 1_200,
          unrealizedPnl: 200,
          liquidationPrice: null,
          leverage: 1,
          positionMode: 'one-way',
          ...(position ? { isOption: true } : {}),
        },
      ],
      orders: [
        ...base.orders,
        {
          account: 'binance-main',
          id: 'call-order',
          symbol: CALL,
          side: 'sell',
          type: 'limit',
          amount: 1,
          filled: 0,
          remaining: 1,
          nativeRemaining: 1,
          price: 900,
          reduceOnly: true,
          ...(order ? { isOption: true } : {}),
        },
      ],
      markets: [
        ...base.markets,
        {
          symbol: CALL,
          account: 'binance-main',
          lastPrice: 600,
          amountStep: 0.01,
          priceStep: 5,
          minAmount: 0.01,
          maxAmount: 1_000,
          maxLeverage: 1,
          contractSize: 1,
          isInverse: false,
          isSpot: false,
          ...(market ? { isOption: true } : {}),
        },
      ],
    };
  };
  const SKIP = `Option positions are left out of bulk requests: ${CALL} long on binance-main.`;

  it.each([
    ['reduce_positions', { kind: 'reduce_positions', scope: {}, percent: 30 }],
    ['close_positions', { kind: 'close_positions', scope: {} }],
  ] as const)('a bulk %s skips the option in one row and resolves the rest as before', (_, step) => {
    const result = resolve(plan(step as OemsIntent), withOption());
    expect(result.commands).toEqual(resolve(plan(step as OemsIntent)).commands);
    expect(result.rejections).toEqual([{ step: 0, kind: step.kind, reason: SKIP }]);
  });

  it('a bulk scope narrowed by account still counts as bulk', () => {
    const result = resolve(plan({ kind: 'close_positions', scope: { accounts: ['binance-main'] } }), withOption());
    expect(result.commands.map((command) => command.args[0])).toEqual([
      { id: 'btc-long', symbol: 'BTCUSDT', side: 'long', amount: 1 },
    ]);
    expect(result.rejections.map((rejection) => rejection.reason)).toEqual([SKIP]);
  });

  it('naming an option position refuses it and still resolves the perp named beside it', () => {
    const result = resolve(plan({ kind: 'close_positions', scope: { symbols: [CALL, 'BTCUSDT'] } }), withOption());
    expect(result.commands.map((command) => command.args[0])).toEqual([
      { id: 'btc-long', symbol: 'BTCUSDT', side: 'long', amount: 1 },
    ]);
    expect(result.rejections).toEqual([{ step: 0, kind: 'close_positions', reason: OEMS_OPTION_REFUSAL }]);
    const reduce = resolve(plan({ kind: 'reduce_positions', scope: { symbols: [CALL] }, percent: 50 }), withOption());
    expect(reduce.commands).toEqual([]);
    expect(reduce.rejections.map((rejection) => rejection.reason)).toEqual([OEMS_OPTION_REFUSAL]);
  });

  it.each([
    [
      'place_order',
      {
        kind: 'place_order',
        account: 'binance-main',
        symbol: CALL,
        side: 'buy',
        orderType: 'limit',
        amount: 1,
        price: 500,
      },
    ],
    [
      'place_stop_loss',
      { kind: 'place_stop_loss', account: 'binance-main', symbol: CALL, side: 'sell', amount: 1, price: 400 },
    ],
    ['set_leverage', { kind: 'set_leverage', account: 'binance-main', symbol: CALL, leverage: 2 }],
    ['amend_order', { kind: 'amend_order', account: 'binance-main', orderId: 'call-order', price: 950 }],
  ] as const)('%s on an option is refused with the one reason', (_, step) => {
    const result = resolve(plan(step as OemsIntent), withOption());
    expect(result.commands).toEqual([]);
    expect(result.rejections).toEqual([{ step: 0, kind: step.kind, reason: OEMS_OPTION_REFUSAL }]);
  });

  it.each([
    ['the market ref', { market: true, position: false, order: false }],
    ['a position ref', { market: false, position: true, order: false }],
    ['an order ref', { market: false, position: false, order: true }],
  ])('any ref on the account and symbol marks it an option: %s', (_, flags) => {
    const result = resolve(
      plan({ kind: 'place_order', account: 'binance-main', symbol: CALL, side: 'buy', orderType: 'market', amount: 1 }),
      withOption(flags),
    );
    expect(result.commands).toEqual([]);
    expect(result.rejections.map((rejection) => rejection.reason)).toEqual([OEMS_OPTION_REFUSAL]);
  });

  it('a bulk cancel leaves option orders out and reports them', () => {
    const result = resolve(plan({ kind: 'cancel_orders', scope: {} }), withOption());
    expect(result.commands).toEqual(resolve(plan({ kind: 'cancel_orders', scope: {} })).commands);
    expect(result.rejections).toEqual([{ step: 0, kind: 'cancel_orders', reason: OEMS_OPTION_REFUSAL }]);
  });

  it('cancelling an option order by symbol cancels nothing and says why', () => {
    const result = resolve(plan({ kind: 'cancel_orders', scope: { symbols: [CALL] } }), withOption());
    expect(result.commands).toEqual([]);
    expect(result.rejections.map((rejection) => rejection.reason)).toEqual([OEMS_OPTION_REFUSAL]);
  });

  it('a book flagged isOption: false everywhere resolves exactly as one with no flag', () => {
    const flaggedFalse: Partial<OemsContext> = {
      positions: base.positions.map((position) => ({ ...position, isOption: false })),
      orders: base.orders.map((order) => ({ ...order, isOption: false })),
      markets: base.markets.map((market) => ({ ...market, isOption: false })),
    };
    const steps: OemsIntent[] = [
      { kind: 'reduce_positions', scope: {}, percent: 30 },
      { kind: 'close_positions', scope: { symbols: ['BTCUSDT'] } },
      { kind: 'cancel_orders', scope: {} },
      {
        kind: 'place_order',
        account: 'binance-main',
        symbol: 'BTCUSDT',
        side: 'buy',
        orderType: 'limit',
        amount: 0.1,
        price: 61_000,
      },
      { kind: 'set_leverage', account: 'binance-main', symbol: 'BTCUSDT', leverage: 3 },
    ];
    expect(resolve(plan(...steps), flaggedFalse)).toEqual(resolve(plan(...steps)));
  });
});

import { describe, it, expect, vi, beforeEach } from 'vitest';
import { CloseCommand } from './CloseCommand';
import type { CommandContext } from '../Command';
import { OrderSide, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import type { ExchangeLike } from '../../types';
import { fillCloses } from '../../order/fillingExchange.fixtures';
import { MemoryPreprocessStore } from '../../preprocess/memoryStore';

// Helper to create mock exchange
function createMockExchange(
  positions: Array<{ symbol: string; side: PositionSide; contracts: number }> = [],
  overrides: Partial<ExchangeLike> = {},
): ExchangeLike {
  const exchange = {
    // A REAL venue id, not 'test': every write now goes through the shared
    // order policy, which asks `exchangeMetadata` about round-down, infinity
    // stops and the reduce-only clamp. A made-up name answers "unknown venue"
    // and no longer exercises the branches these tests are about.
    name: 'binance',
    store: {
      markets: [
        { id: 'BTCUSDT', symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.01 } },
        { id: 'ETHUSDT', symbol: 'ETHUSDT', base: 'ETH', quote: 'USDT', precision: { amount: 0.01, price: 0.01 } },
        { id: 'WIFUSDT', symbol: 'WIFUSDT', base: 'WIF', quote: 'USDT', precision: { amount: 1, price: 0.0001 } },
        { id: 'SOLUSDT', symbol: 'SOLUSDT', base: 'SOL', quote: 'USDT', precision: { amount: 0.1, price: 0.001 } },
      ],
      tickers: [
        { symbol: 'BTCUSDT', last: 50000 },
        { symbol: 'ETHUSDT', last: 3000 },
        { symbol: 'WIFUSDT', last: 2.5 },
        { symbol: 'SOLUSDT', last: 150 },
      ],
      orders: [],
      positions,
      loaded: { positions: true, positionsComplete: true },
    },
    emitter: {
      on: vi.fn(),
      off: vi.fn(),
      emit: vi.fn(),
    },
    ...overrides,
  } as unknown as ExchangeLike;
  return 'placeOrder' in overrides ? exchange : fillCloses(exchange, ['order-123']);
}

// Helper to create mock context
function createMockContext(
  args: string[],
  exchange: ExchangeLike | null = null,
  symbol = 'BTCUSDT',
  preprocessStore?: MemoryPreprocessStore,
): CommandContext {
  return {
    raw: args.join(' '),
    args: { _: args },
    symbol,
    accountName: 'test-account',
    exchange,
    preprocessStore,
    adapter: {
      print: vi.fn(),
      printInfo: vi.fn(),
      printError: vi.fn(),
      printSuccess: vi.fn(),
      printWarning: vi.fn(),
      listAccounts: vi.fn().mockReturnValue([]),
      getAccount: vi.fn(),
      addAccount: vi.fn(),
      updateAccount: vi.fn(),
      removeAccount: vi.fn(),
      setDefaultAccount: vi.fn(),
      getDefaultSymbol: vi.fn(),
      setDefaultSymbol: vi.fn(),
      getActiveAccounts: vi.fn().mockReturnValue([]),
      createExchange: vi.fn(),
      startExchange: vi.fn(),
      stopExchange: vi.fn(),
    },
  } as CommandContext;
}

describe('MEXC close sizing before shared order preparation', () => {
  it.each([
    ['100%', 130],
    ['50%', 260],
    ['$1300', 130],
  ] as const)('preserves 130 native contracts from %s', async (size, full) => {
    const market = {
      reduceOnlyMarket: false,
      id: 'DOGE_USDT',
      symbol: 'DOGEUSDT',
      base: 'DOGE',
      quote: 'USDT',
      contractSize: 100,
      precision: { amount: 100, price: 0.00001 },
      limits: { amount: { min: 100, max: 44500000 } },
    };
    const exchange = createMockExchange([], {
      name: 'mexc',
      store: {
        markets: [market],
        positions: [
          { symbol: market.symbol, side: PositionSide.Long, contracts: full * 100, extra: { contractsNative: full } },
        ],
        orders: [],
        tickers: [{ symbol: market.symbol, last: 0.1 }],
      },
    } as never);
    const result = await new CloseCommand().execute(createMockContext(['close', size], exchange, market.symbol));
    expect(result.success).toBe(true);
    expect(exchange.placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 130 }));
  });

  it('floors a partial percent close to the native step per policy option (a)', async () => {
    const market = {
      reduceOnlyMarket: false,
      id: 'DOGE_USDT',
      symbol: 'DOGEUSDT',
      base: 'DOGE',
      quote: 'USDT',
      contractSize: 100,
      precision: { amount: 100, price: 0.00001 },
      limits: { amount: { min: 100, max: 44500000 } },
    };
    const exchange = createMockExchange([], {
      name: 'mexc',
      store: {
        markets: [market],
        positions: [
          { symbol: market.symbol, side: PositionSide.Long, contracts: 26100, extra: { contractsNative: 261 } },
        ],
        orders: [],
        tickers: [{ symbol: market.symbol, last: 0.1 }],
      },
    } as never);
    const result = await new CloseCommand().execute(createMockContext(['close', '50%'], exchange, market.symbol));
    expect(result.success).toBe(true);
    expect(exchange.placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 130 }));
  });
});

describe('CloseCommand', () => {
  let command: CloseCommand;

  beforeEach(() => {
    command = new CloseCommand();
  });

  describe('command properties', () => {
    it('has correct name', () => {
      expect(command.name).toBe('close');
    });

    it('has correct aliases', () => {
      expect(command.aliases).toContain('c');
    });

    it('has correct description', () => {
      expect(command.description).toBe('Close a position fully or partially');
    });

    it('requires connection', () => {
      expect(command.requiresConnection).toBe(true);
    });
  });

  describe('error handling', () => {
    it('returns error when not connected to exchange', async () => {
      const ctx = createMockContext(['close']);
      const result = await command.execute(ctx);

      expect(result.success).toBe(false);
      expect(result.error).toBe('Not connected to exchange');
    });

    it('returns error when exchange does not support placing orders', async () => {
      const exchange = createMockExchange([], { placeOrder: undefined });
      const ctx = createMockContext(['close'], exchange);
      const result = await command.execute(ctx);

      expect(result.success).toBe(false);
      expect(result.error).toBe('Exchange does not support placing orders');
    });

    it('returns error when both long and short are specified', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      const ctx = createMockContext(['close', 'long', 'short'], exchange);
      const result = await command.execute(ctx);

      expect(result.success).toBe(false);
      expect(result.error).toBe('Cannot have both long and short closing requests');
    });
  });

  it('refuses a full close when native sizing is unknown', async () => {
    const exchange = createMockExchange([
      { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 2, extra: { contractsNative: 1 } } as never,
    ]);
    await expect(command.execute(createMockContext(['close'], exchange))).rejects.toThrow(/unknown/i);
    expect(exchange.placeOrder).not.toHaveBeenCalled();
  });
  it('refuses a position-percentage close when native sizing is unknown', async () => {
    const exchange = createMockExchange([
      { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 2, extra: { contractsNative: 1 } } as never,
    ]);
    const result = await command.execute(createMockContext(['close', '50%'], exchange));
    expect(result.success).toBe(false);
    expect(result.error).toMatch(/unknown/i);
    expect(exchange.placeOrder).not.toHaveBeenCalled();
  });

  describe('closing positions', () => {
    it('closes long position with sell order', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 0.5 }]);
      const ctx = createMockContext(['close'], exchange, 'BTCUSDT');
      const result = await command.execute(ctx);

      expect(result.success).toBe(true);
      expect(exchange.placeOrder).toHaveBeenCalledWith(
        expect.objectContaining({
          symbol: 'BTCUSDT',
          side: OrderSide.Sell,
          type: OrderType.Market,
          amount: 0.5,
          reduceOnly: true,
        }),
      );
      expect(ctx.adapter.printSuccess).toHaveBeenCalledWith('Positions closed');
    });

    it('closes short position with buy order', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Short, contracts: -0.5 }]);
      const ctx = createMockContext(['close'], exchange, 'BTCUSDT');
      const result = await command.execute(ctx);

      expect(result.success).toBe(true);
      expect(exchange.placeOrder).toHaveBeenCalledWith(
        expect.objectContaining({
          symbol: 'BTCUSDT',
          side: OrderSide.Buy,
          type: OrderType.Market,
          amount: 0.5,
          reduceOnly: true,
        }),
      );
    });

    it('closes only long positions when "long" specified', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 0.5 },
        { symbol: 'BTCUSDT', side: PositionSide.Short, contracts: -0.3 },
      ]);
      const ctx = createMockContext(['close', 'long'], exchange, 'BTCUSDT');
      const result = await command.execute(ctx);

      expect(result.success).toBe(true);
      expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
      expect(exchange.placeOrder).toHaveBeenCalledWith(
        expect.objectContaining({
          side: OrderSide.Sell,
          amount: 0.5,
        }),
      );
    });

    it('closes only short positions when "short" specified', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 0.5 },
        { symbol: 'BTCUSDT', side: PositionSide.Short, contracts: -0.3 },
      ]);
      const ctx = createMockContext(['close', 'short'], exchange, 'BTCUSDT');
      const result = await command.execute(ctx);

      expect(result.success).toBe(true);
      expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
      expect(exchange.placeOrder).toHaveBeenCalledWith(
        expect.objectContaining({
          side: OrderSide.Buy,
          amount: 0.3,
        }),
      );
    });

    it('closes position for specific symbol', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 0.5 },
        { symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 1.0 },
      ]);
      const ctx = createMockContext(['close', 'ETHUSDT'], exchange, 'BTCUSDT');
      const result = await command.execute(ctx);

      expect(result.success).toBe(true);
      expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
      expect(exchange.placeOrder).toHaveBeenCalledWith(
        expect.objectContaining({
          symbol: 'ETHUSDT',
          amount: 1.0,
        }),
      );
    });

    it('closes short position for specific symbol', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Short, contracts: -0.5 },
        { symbol: 'ETHUSDT', side: PositionSide.Short, contracts: -1.0 },
      ]);
      const ctx = createMockContext(['close', 'short', 'ETHUSDT'], exchange, 'BTCUSDT');
      const result = await command.execute(ctx);

      expect(result.success).toBe(true);
      expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
      expect(exchange.placeOrder).toHaveBeenCalledWith(
        expect.objectContaining({
          symbol: 'ETHUSDT',
          side: OrderSide.Buy,
          amount: 1.0,
        }),
      );
    });

    it('closes multiple symbols specified with comma', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 0.5 },
        { symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 1.0 },
      ]);
      const ctx = createMockContext(['close', 'BTCUSDT,ETHUSDT'], exchange, 'WIFUSDT');
      const result = await command.execute(ctx);

      expect(result.success).toBe(true);
      expect(exchange.placeOrder).toHaveBeenCalledTimes(2);
    });

    it('says so when nothing matches', async () => {
      const exchange = createMockExchange([{ symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 1.0 }]);
      const ctx = createMockContext(['close'], exchange, 'BTCUSDT');
      const result = await command.execute(ctx);

      expect(result.success).toBe(true);
      expect(ctx.adapter.printInfo).toHaveBeenCalledWith('No open position on BTCUSDT');
      expect(ctx.adapter.printSuccess).not.toHaveBeenCalled();
      expect(exchange.placeOrder).not.toHaveBeenCalled();
    });

    it('skips positions with zero contracts', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 0 }]);
      const ctx = createMockContext(['close'], exchange, 'BTCUSDT');
      const result = await command.execute(ctx);

      expect(result.success).toBe(true);
      expect(ctx.adapter.printInfo).toHaveBeenCalledWith('No open position on BTCUSDT');
      expect(ctx.adapter.printSuccess).not.toHaveBeenCalled();
      expect(exchange.placeOrder).not.toHaveBeenCalled();
    });
  });

  // TEAL-1175: `close long` while short said "Positions closed".
  describe('when a named position is not open', () => {
    const short = [{ symbol: 'BTCUSDT', side: PositionSide.Short, contracts: 1 }];
    const long = (symbol: string) => ({ symbol, side: PositionSide.Long, contracts: 1 });
    const closes = (exchange: ExchangeLike) =>
      vi.mocked(exchange.placeOrder!).mock.calls.map(([order]) => `${order.symbol} ${order.side}`);

    it.each([
      [['close', 'long'], short, 'No open long position on BTCUSDT'],
      [['close', 'long', '50%'], short, 'No open long position on BTCUSDT'],
      [['close', 'short'], [], 'No open short position on BTCUSDT'],
      [['close', '50%'], [], 'No open position on BTCUSDT'],
    ])('%j says so and sends nothing', async (args, positions, says) => {
      const exchange = createMockExchange(positions);
      const ctx = createMockContext(args, exchange, 'BTCUSDT');
      expect((await command.execute(ctx)).success).toBe(true);
      expect(ctx.adapter.printInfo).toHaveBeenCalledWith(says);
      expect(exchange.placeOrder).not.toHaveBeenCalled();
      expect(ctx.adapter.printSuccess).not.toHaveBeenCalled();
    });

    it('closes what is open and names the rest', async () => {
      const exchange = createMockExchange([{ symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 1 }]);
      const ctx = createMockContext(['close', 'BTCUSDT,ETHUSDT'], exchange, 'BTCUSDT');
      expect((await command.execute(ctx)).success).toBe(true);
      expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
      expect(ctx.adapter.printWarning).toHaveBeenCalledWith('No open position on BTCUSDT');
    });

    // A loaded table alone proves nothing: a row can be missing from it for a moment.
    describe.each([[{ positions: true, positionsComplete: false }], [{ positions: true }]])('while %j', (loaded) => {
      const incomplete = (positions: Parameters<typeof createMockExchange>[0]) => {
        const exchange = createMockExchange(positions);
        exchange.store!.loaded = loaded as never;
        return exchange;
      };

      it.each([
        [['close'], [], 'No position is listed on BTCUSDT'],
        [['close', 'long'], short, 'No long position is listed on BTCUSDT'],
        [['close', 'all'], [], 'No open positions are listed'],
        [['close', 'longs'], short, 'No long positions are listed'],
      ])('%j does not call it closed', async (args, positions, says) => {
        const exchange = incomplete(positions);
        const ctx = createMockContext(args, exchange, 'BTCUSDT');
        const result = await command.execute(ctx);
        expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
        expect(result.error).toContain(says);
        expect(result.error).toContain('may still be open. Nothing was closed. Check your positions.');
        expect(exchange.placeOrder).not.toHaveBeenCalled();
      });

      it('closes what is listed, then fails for the rest', async () => {
        const exchange = incomplete([{ symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 1 }]);
        const ctx = createMockContext(['close', '50%', 'BTCUSDT,ETHUSDT'], exchange, 'BTCUSDT');
        exchange.placeOrder = vi.fn(async () => ['order-id']);
        const result = await command.execute(ctx);
        expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
        expect(ctx.adapter.printSuccess).toHaveBeenCalledWith('Partial close placed');
        expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
        expect(result.error).toContain('No position is listed on BTCUSDT');
      });

      it.each(['all', 'longs'])('close %s closes what is listed, then fails for the rest', async (head) => {
        const exchange = incomplete([long('BTCUSDT')]);
        const ctx = createMockContext(['close', head], exchange);
        const result = await command.execute(ctx);
        expect(closes(exchange)).toEqual(['BTCUSDT sell']);
        expect(ctx.adapter.printSuccess).toHaveBeenCalledTimes(1);
        expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
        expect(result.error).toContain('may still be open. Check your positions.');
      });

      it.each([
        ['the account', (exchange: ExchangeLike) => (exchange.store!.options = { isHedged: true })],
        [
          'the position',
          (exchange: ExchangeLike) => (exchange.store!.positions![0].positionMode = PositionMode.Hedged),
        ],
      ])('close fails after one leg when %s is hedged', async (_, hedge) => {
        const exchange = incomplete([long('BTCUSDT')]);
        hedge(exchange);
        const ctx = createMockContext(['close'], exchange);
        const result = await command.execute(ctx);
        expect(closes(exchange)).toEqual(['BTCUSDT sell']);
        expect(vi.mocked(ctx.adapter.printSuccess).mock.calls).toEqual([['Closed 1 listed position(s)']]);
        expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
        expect(result.error).toContain('Only one side is listed on BTCUSDT');
      });

      it.each([
        ['one-way', ['close'], [long('BTCUSDT')], false],
        ['both legs listed', ['close'], [long('BTCUSDT'), ...short], true],
        ['side named', ['close', 'long'], [long('BTCUSDT')], true],
      ])('close succeeds when nothing can be missing: %s', async (_, args, positions, isHedged) => {
        const exchange = incomplete(positions);
        exchange.store!.options = { isHedged };
        expect((await command.execute(createMockContext(args, exchange))).success).toBe(true);
        expect(exchange.placeOrder).toHaveBeenCalledTimes(positions.length);
      });
    });

    // `buy 1; close`: the engine's flag is still true from its last full read, before the fill.
    describe('where the exchange has a fresh positions read', () => {
      const fresh = (
        before: Parameters<typeof createMockExchange>[0],
        read: () => { after?: typeof before; skipped?: string[] },
      ) => {
        const exchange = createMockExchange(before);
        exchange.capabilities = { freshPositions: true };
        const rows = () => exchange.store!.positions ?? [];
        let listed = false;
        exchange.readPositions = vi.fn(async () => {
          const { after, skipped = [] } = read();
          if (after && !listed) {
            listed = true;
            const sent = closes(exchange);
            exchange.store!.positions = after as never;
            // The fills of closes sent before this read arrive after it.
            const closed = (p: { symbol: string; side: PositionSide }) =>
              sent.includes(`${p.symbol} ${p.side === PositionSide.Long ? 'sell' : 'buy'}`);
            setTimeout(() => (exchange.store!.positions = rows().filter((p) => !closed(p))), 10);
          }
          return { skipped, open: rows() };
        });
        return exchange;
      };

      it.each([
        [['close'], [], [long('BTCUSDT')], ['BTCUSDT sell']],
        [['close', '50%'], [], [long('BTCUSDT')], ['BTCUSDT sell']],
        [['close', 'short'], [], short, ['BTCUSDT buy']],
        [['close', 'all'], [], [long('BTCUSDT')], ['BTCUSDT sell']],
        [['close', 'shorts'], [long('ETHUSDT')], [long('ETHUSDT'), ...short], ['BTCUSDT buy']],
        // The read may still list a position whose close is on its way: it is not closed twice.
        [['close', 'all'], [long('ETHUSDT')], [long('ETHUSDT'), ...short], ['ETHUSDT sell', 'BTCUSDT buy']],
        [
          ['close', 'BTCUSDT,ETHUSDT'],
          [long('ETHUSDT')],
          [long('ETHUSDT'), long('BTCUSDT')],
          ['ETHUSDT sell', 'BTCUSDT sell'],
        ],
      ])('%j closes a position only the read shows', async (args, before, after, sent) => {
        const exchange = fresh(before, () => ({ after }));
        expect((await command.execute(createMockContext(args, exchange))).success).toBe(true);
        expect(closes(exchange)).toEqual(sent);
        // One to find what is missing, one to confirm the full closes.
        expect(exchange.readPositions).toHaveBeenCalledTimes(args.includes('50%') ? 1 : 2);
      });

      it('closes the hedge leg only the read shows', async () => {
        const exchange = fresh([long('BTCUSDT')], () => ({ after: [long('BTCUSDT'), ...short] }));
        exchange.store!.options = { isHedged: true };
        expect((await command.execute(createMockContext(['close'], exchange))).success).toBe(true);
        expect(closes(exchange)).toEqual(['BTCUSDT sell', 'BTCUSDT buy']);
      });

      it('refuses a partial close that the read shows to be ambiguous, with nothing sent', async () => {
        const exchange = fresh([long('BTCUSDT')], () => ({ after: [long('BTCUSDT'), ...short] }));
        exchange.store!.options = { isHedged: true };
        const result = await command.execute(createMockContext(['close', '50%'], exchange));
        expect(result.error).toContain('Multiple positions on BTCUSDT');
        expect(exchange.placeOrder).not.toHaveBeenCalled();
      });

      it.each([['close'], ['close all'], ['close long']])('%s fails when the read skips it or throws', async (line) => {
        for (const read of [
          () => ({ skipped: ['BTCUSDT'] }),
          () => {
            throw new Error('offline');
          },
        ]) {
          const exchange = fresh([], read);
          const result = await command.execute(createMockContext(line.split(' '), exchange));
          expect(result).toMatchObject({ success: false, errorDetails: { outcome: 'unknown' } });
          expect(result.error).toContain('one may still be open. Nothing was closed');
          expect(exchange.placeOrder).not.toHaveBeenCalled();
        }
      });

      it('says which symbol is flat and which one the read could not show', async () => {
        const exchange = fresh([], () => ({ skipped: ['ETHUSDT'] }));
        const result = await command.execute(createMockContext(['close', 'BTCUSDT,ETHUSDT'], exchange));
        expect(result.error).toMatch(/^No open position on BTCUSDT\. No position is listed on ETHUSDT, but/);
        expect(result.errorDetails).toMatchObject({ outcome: 'unknown' });
      });

      it.each(['close', 'close all'])('%s closes both rows of one leg, once each', async (line) => {
        const rows = [long('BTCUSDT'), long('BTCUSDT')];
        const exchange = fresh(rows, () => ({ after: rows }));
        exchange.store!.options = { isHedged: true };
        expect((await command.execute(createMockContext(line.split(' '), exchange))).success).toBe(true);
        expect(closes(exchange)).toEqual(['BTCUSDT sell', 'BTCUSDT sell']);
        expect(exchange.readPositions).toHaveBeenCalledTimes(2);
      });

      it('reads only to confirm when every named position is listed', async () => {
        const exchange = fresh([long('BTCUSDT')], () => ({}));
        expect((await command.execute(createMockContext(['close'], exchange))).success).toBe(true);
        expect(exchange.readPositions).toHaveBeenCalledTimes(1);
        const [sentAt] = vi.mocked(exchange.placeOrder!).mock.invocationCallOrder;
        expect(sentAt).toBeLessThan(vi.mocked(exchange.readPositions!).mock.invocationCallOrder[0]);
      });

      it('close all leaves a whitelisted position alone, also when only the read shows it', async () => {
        const store = new MemoryPreprocessStore();
        store.addToWhitelist('ETHUSDT');
        store.addToWhitelist('SOLUSDT');
        const after = [long('BTCUSDT'), long('ETHUSDT')];
        const exchange = fresh([long('BTCUSDT')], () => ({ after, skipped: ['SOLUSDT'] }));
        const ctx = createMockContext(['close', 'all'], exchange, 'BTCUSDT', store);
        expect((await command.execute(ctx)).success).toBe(true);
        expect(closes(exchange)).toEqual(['BTCUSDT sell']);
        expect(ctx.adapter.printWarning).toHaveBeenCalledWith('Skipping whitelisted: ETHUSDT');
      });
    });

    // Without a fresh read the flag counts as it stood: a fill from this very close can clear it.
    it('close all succeeds when its own close clears a complete list', async () => {
      const exchange = createMockExchange([long('BTCUSDT')]);
      exchange.placeOrder = vi.fn(async () => {
        Object.assign(exchange.store!, { positions: [], loaded: { positions: true, positionsComplete: false } });
        // The next full read proves the list again.
        setTimeout(() => (exchange.store!.loaded = { positions: true, positionsComplete: true } as never), 150);
        return ['order-1'];
      });
      expect((await command.execute(createMockContext(['close', 'all'], exchange))).success).toBe(true);
    });
  });

  describe('partial close (Phase 3)', () => {
    it('closes the given USD notional', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      await command.execute(createMockContext(['close', '$1000'], exchange, 'BTCUSDT'));
      const order = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls[0][0];
      expect(order.reduceOnly).toBe(true);
      expect(order.type).toBe(OrderType.Market);
      expect(order.side).toBe(OrderSide.Sell); // Long → Sell
      // 1000 / 50000 = 0.02
      expect(order.amount).toBeCloseTo(0.02);
    });

    it('accepts the suffix USD form too', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      await command.execute(createMockContext(['close', '1000$'], exchange, 'BTCUSDT'));
      const order = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls[0][0];
      expect(order.amount).toBeCloseTo(0.02);
    });

    it('closes the given percent of position', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Short, contracts: 0.6 }]);
      await command.execute(createMockContext(['close', '50%'], exchange, 'BTCUSDT'));
      const order = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls[0][0];
      expect(order.side).toBe(OrderSide.Buy); // Short → Buy
      expect(order.amount).toBeCloseTo(0.3);
    });

    it('caps at the position size — 200% does not flip', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      await command.execute(createMockContext(['close', '200%'], exchange, 'BTCUSDT'));
      const order = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls[0][0];
      expect(order.amount).toBe(1);
    });

    it('errors on hedge ambiguity unless long/short specified', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 },
        { symbol: 'BTCUSDT', side: PositionSide.Short, contracts: 0.5 },
      ]);
      const result = await command.execute(createMockContext(['close', '50%'], exchange, 'BTCUSDT'));
      expect(result.success).toBe(false);
      expect(exchange.placeOrder).not.toHaveBeenCalled();
    });

    it('rejects bare numbers per Phase 0 decision 1', async () => {
      // 'close 100' looks like a symbol attempt; since 100 is not a
      // market and not a size token, it falls through to the default
      // (full close) on focused symbol. The behavior we care about is
      // that we do NOT silently treat 100 as USD or coins.
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      const result = await command.execute(createMockContext(['close', '100'], exchange));
      expect(result.success).toBe(false);
      expect(result.error).toMatch(/unknown argument/i);
      expect(exchange.placeOrder).not.toHaveBeenCalled();
    });

    it('e2e: `close 1000$` with a base="1000" market still partial-closes correctly', async () => {
      // The validateSymbols fix locks in: '1000$' is never absorbed
      // as a symbol, even when an exchange has a market whose base
      // prefix-matches '1000'.
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      exchange.store!.markets = [
        ...exchange.store!.markets!,
        { id: '1000USDT', symbol: '1000USDT', base: '1000', quote: 'USDT', precision: { amount: 1, price: 0.0001 } } as never,
      ];
      exchange.store!.tickers = [...exchange.store!.tickers!, { symbol: '1000USDT', last: 0.5 } as never];
      await command.execute(createMockContext(['close', '1000$'], exchange, 'BTCUSDT'));
      const order = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls[0][0];
      expect(order.symbol).toBe('BTCUSDT');
      expect(order.reduceOnly).toBe(true);
      // $1000 / 50000 = 0.02 BTC
      expect(order.amount).toBeCloseTo(0.02);
    });
  });

  describe('global close (longs / shorts / allpos / all)', () => {
    function multiPositions() {
      return [
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 },
        { symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 10 },
        { symbol: 'SOLUSDT', side: PositionSide.Short, contracts: 100 },
        { symbol: 'WIFUSDT', side: PositionSide.Short, contracts: 200 },
      ];
    }

    it('"close longs" closes every long position with reduce-only sells', async () => {
      const exchange = createMockExchange(multiPositions());
      const ctx = createMockContext(['close', 'longs'], exchange, 'BTCUSDT');
      const r = await command.execute(ctx);
      expect(r.success).toBe(true);
      const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0]);
      expect(calls).toHaveLength(2);
      expect(calls.every((o) => o.side === OrderSide.Sell)).toBe(true);
      expect(calls.every((o) => o.reduceOnly === true)).toBe(true);
      expect(calls.map((o) => o.symbol).sort()).toEqual(['BTCUSDT', 'ETHUSDT']);
      expect(ctx.adapter.printSuccess).toHaveBeenCalledWith('Closed 2 long position(s)');
    });

    it('"close shorts" closes every short position with reduce-only buys', async () => {
      const exchange = createMockExchange(multiPositions());
      const ctx = createMockContext(['close', 'shorts'], exchange, 'BTCUSDT');
      const r = await command.execute(ctx);
      expect(r.success).toBe(true);
      const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0]);
      expect(calls).toHaveLength(2);
      expect(calls.every((o) => o.side === OrderSide.Buy)).toBe(true);
      expect(calls.map((o) => o.symbol).sort()).toEqual(['SOLUSDT', 'WIFUSDT']);
    });

    it('"close allpos" and "close all" both close every position', async () => {
      for (const head of ['allpos', 'all']) {
        const exchange = createMockExchange(multiPositions());
        const ctx = createMockContext(['close', head], exchange, 'BTCUSDT');
        const r = await command.execute(ctx);
        expect(r.success).toBe(true);
        const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls;
        expect(calls).toHaveLength(4);
        expect(ctx.adapter.printSuccess).toHaveBeenCalledWith('Closed 4 open position(s)');
      }
    });

    it('"close longs <pct>" partial-closes every long', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 },
        { symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 10 },
      ]);
      const ctx = createMockContext(['close', 'longs', '50%'], exchange, 'BTCUSDT');
      const r = await command.execute(ctx);
      expect(r.success).toBe(true);
      const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0]);
      expect(calls).toHaveLength(2);
      const bySymbol = Object.fromEntries(calls.map((o) => [o.symbol, o]));
      expect(bySymbol.BTCUSDT.amount).toBeCloseTo(0.5);
      expect(bySymbol.ETHUSDT.amount).toBeCloseTo(5);
      expect(ctx.adapter.printSuccess).toHaveBeenCalledWith('Partial close placed on 2 long position(s)');
    });

    it('"close longs $1000" partial-closes by USD per leg', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 },
        { symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 10 },
      ]);
      // BTC@50_000 → $1000 = 0.02. ETH@3000 → $1000 ≈ 0.333.
      await command.execute(createMockContext(['close', 'longs', '$1000'], exchange, 'BTCUSDT'));
      const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0]);
      const bySymbol = Object.fromEntries(calls.map((o) => [o.symbol, o]));
      expect(bySymbol.BTCUSDT.amount).toBeCloseTo(0.02);
      expect(bySymbol.ETHUSDT.amount).toBeCloseTo(0.333, 2);
    });

    it('reports the no-op case rather than firing zero orders', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      const ctx = createMockContext(['close', 'shorts'], exchange, 'BTCUSDT');
      const r = await command.execute(ctx);
      expect(r.success).toBe(true);
      expect(exchange.placeOrder).not.toHaveBeenCalled();
      expect(ctx.adapter.printInfo).toHaveBeenCalledWith('No open short positions');
    });

    it('one symbol with no loaded market does not abort the sweep', async () => {
      // `nativeCloseSize` REFUSES a missing market rather than falling back to
      // base units. That refusal has to land inside the per-position catch —
      // it used to sit outside it, so one unloaded symbol would have thrown
      // past the catch and killed every close after it.
      const exchange = createMockExchange(multiPositions());
      exchange.store!.markets = exchange.store!.markets!.filter((m) => m.symbol !== 'ETHUSDT');

      const r = await command.execute(createMockContext(['close', 'allpos'], exchange, 'BTCUSDT'));

      // ETH is still open, so the sweep as a whole is not a success.
      expect(r).toMatchObject({ success: false, errorDetails: { outcome: 'rejected', partialOrderCount: 3 } });
      const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0]);
      expect(calls.map((o) => o.symbol).sort()).toEqual(['BTCUSDT', 'SOLUSDT', 'WIFUSDT']);
    });

    it('skips zero-contract positions even with `allpos`', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 },
        { symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 0 },
      ]);
      await command.execute(createMockContext(['close', 'allpos'], exchange, 'BTCUSDT'));
      const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls;
      expect(calls).toHaveLength(1);
      expect(calls[0][0].symbol).toBe('BTCUSDT');
    });

    it('caps partial close at the position size on each leg', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      // 200% should not flip the position — capped at 100%.
      await command.execute(createMockContext(['close', 'longs', '200%'], exchange, 'BTCUSDT'));
      const order = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls[0][0];
      expect(order.amount).toBeCloseTo(1);
    });
  });

  describe('whitelist', () => {
    it('skips whitelisted symbols on `close allpos`', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 },
        { symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 10 },
        { symbol: 'SOLUSDT', side: PositionSide.Short, contracts: 100 },
      ]);
      const store = new MemoryPreprocessStore();
      store.addToWhitelist('ETHUSDT');
      const ctx = createMockContext(['close', 'allpos'], exchange, 'BTCUSDT', store);
      const r = await command.execute(ctx);
      expect(r.success).toBe(true);
      const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0]);
      expect(calls).toHaveLength(2);
      expect(calls.map((o) => o.symbol).sort()).toEqual(['BTCUSDT', 'SOLUSDT']);
      expect(ctx.adapter.printWarning).toHaveBeenCalledWith('Skipping whitelisted: ETHUSDT');
    });

    it('skips whitelisted on `close longs`', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 },
        { symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 10 },
      ]);
      const store = new MemoryPreprocessStore();
      store.addToWhitelist('BTCUSDT');
      const ctx = createMockContext(['close', 'longs'], exchange, 'BTCUSDT', store);
      const r = await command.execute(ctx);
      expect(r.success).toBe(true);
      const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0]);
      expect(calls.map((o) => o.symbol)).toEqual(['ETHUSDT']);
    });

    it('reports the no-op-after-whitelist case with the skipped list', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      const store = new MemoryPreprocessStore();
      store.addToWhitelist('BTCUSDT');
      const ctx = createMockContext(['close', 'longs'], exchange, 'BTCUSDT', store);
      const r = await command.execute(ctx);
      expect(r.success).toBe(true);
      expect(exchange.placeOrder).not.toHaveBeenCalled();
      expect(ctx.adapter.printInfo).toHaveBeenCalledWith('No open long positions (skipped whitelisted: BTCUSDT)');
    });

    it('symbol-scoped close still fires on a whitelisted symbol (whitelist only gates the global path)', async () => {
      const exchange = createMockExchange([{ symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 }]);
      const store = new MemoryPreprocessStore();
      store.addToWhitelist('BTCUSDT');
      // `close BTCUSDT` (not `close allpos`) — explicit symbol target,
      // user knew what they were doing. Whitelist should NOT block it.
      const ctx = createMockContext(['close', 'BTCUSDT'], exchange, 'BTCUSDT', store);
      const r = await command.execute(ctx);
      expect(r.success).toBe(true);
      expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
    });

    it('case-insensitive: whitelisting "btcusdt" matches a position with symbol "BTCUSDT"', async () => {
      const exchange = createMockExchange([
        { symbol: 'BTCUSDT', side: PositionSide.Long, contracts: 1 },
        { symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 10 },
      ]);
      const store = new MemoryPreprocessStore();
      store.addToWhitelist('btcusdt'); // lowercase add → uppercased internally
      const ctx = createMockContext(['close', 'allpos'], exchange, 'BTCUSDT', store);
      await command.execute(ctx);
      const calls = (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls.map((c) => c[0]);
      expect(calls.map((o) => o.symbol)).toEqual(['ETHUSDT']);
    });
  });
});

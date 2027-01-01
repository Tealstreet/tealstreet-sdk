import { beforeEach, describe, expect, it, vi } from 'vitest';
import { MarginType, PositionMode, PositionSide, type Position } from '@tealstreet/safe-cex/src/types';
import { MarginModeCommand } from './MarginModeCommand';
import { LeverageCommand } from './LeverageCommand';
import type { CommandContext } from '../Command';
import type { CLIPlatformAdapter, ExchangeLike } from '../../types';

function pos(p: Partial<Position> = {}): Position {
  return {
    id: 'pos1',
    symbol: 'BTCUSDT',
    side: PositionSide.Long,
    entryPrice: 50_000,
    notional: 50_000,
    leverage: 5,
    marginType: MarginType.Isolated,
    positionMode: PositionMode.OneWay,
    unrealizedPnl: 0,
    contracts: 1,
    liquidationPrice: 0,
    ...p,
  } as Position;
}

function makeAdapter(): CLIPlatformAdapter {
  return {
    print: vi.fn(),
    printInfo: vi.fn(),
    printError: vi.fn(),
    printSuccess: vi.fn(),
    printWarning: vi.fn(),
    printRaw: vi.fn(),
  } as unknown as CLIPlatformAdapter;
}

function makeExchange(opts: { name?: string; positions?: Position[]; fetched?: MarginType } = {}): ExchangeLike {
  return {
    name: opts.name ?? 'binance',
    store: {
      markets: [
        { id: 'BTCUSDT', symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.01 } },
        { id: 'ETHUSDT', symbol: 'ETHUSDT', base: 'ETH', quote: 'USDT', precision: { amount: 0.01, price: 0.01 } },
      ],
      tickers: [
        { symbol: 'BTCUSDT', last: 50_000 },
        { symbol: 'ETHUSDT', last: 3_000 },
      ],
      orders: [],
      positions: opts.positions ?? [],
      fetchedLeverage: opts.fetched ? { BTCUSDT: { buyLeverage: 5, sellLeverage: 5, marginType: opts.fetched } } : {},
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    changeMarginType: vi.fn().mockResolvedValue(undefined),
    fetchLeverageForSymbol: vi.fn().mockResolvedValue(null),
  } as unknown as ExchangeLike;
}

function ctx(args: string[], exchange: ExchangeLike | null, adapter = makeAdapter(), extra = {}): CommandContext {
  return {
    raw: args.join(' '),
    args: { _: args },
    symbol: 'BTCUSDT',
    accountName: 'a',
    exchange,
    adapter,
    ...extra,
  } as unknown as CommandContext;
}

describe('MarginModeCommand', () => {
  let cmd: MarginModeCommand;
  beforeEach(() => {
    cmd = new MarginModeCommand();
  });

  it('matches its alias', () => {
    expect(cmd.matches('mmode')).toBe(true);
  });

  it('errors when not connected', async () => {
    const r = await cmd.execute(ctx(['marginmode'], null));
    expect(r.success).toBe(false);
  });

  describe('read', () => {
    it('reads the open position first', async () => {
      const adapter = makeAdapter();
      const ex = makeExchange({ positions: [pos()], fetched: MarginType.Cross });
      await cmd.execute(ctx(['marginmode'], ex, adapter));
      expect(adapter.printInfo).toHaveBeenCalledWith('BTCUSDT: isolated');
      expect(ex.changeMarginType).not.toHaveBeenCalled();
    });

    it('falls back to the fetched setting of a flat symbol', async () => {
      const adapter = makeAdapter();
      const ex = makeExchange({ positions: [pos({ contracts: 0 })], fetched: MarginType.Cross });
      await cmd.execute(ctx(['marginmode'], ex, adapter));
      expect(adapter.printInfo).toHaveBeenCalledWith('BTCUSDT: cross');
      expect(ex.fetchLeverageForSymbol).not.toHaveBeenCalled();
    });

    it('asks the venue when the store has nothing, for a named symbol', async () => {
      const adapter = makeAdapter();
      const ex = makeExchange();
      (ex.fetchLeverageForSymbol as ReturnType<typeof vi.fn>).mockResolvedValue({
        buyLeverage: 3,
        sellLeverage: 3,
        marginType: MarginType.Cross,
      });
      await cmd.execute(ctx(['marginmode', 'ETHUSDT'], ex, adapter));
      expect(ex.fetchLeverageForSymbol).toHaveBeenCalledWith('ETHUSDT');
      expect(adapter.printInfo).toHaveBeenCalledWith('ETHUSDT: cross');
    });

    it('reads the mode of a coin whose leverage is known before its mode', async () => {
      const adapter = makeAdapter();
      const ex = makeExchange();
      const rails = { buyLeverage: 20, sellLeverage: 20 };
      (ex.fetchLeverageForSymbol as ReturnType<typeof vi.fn>).mockResolvedValue(rails);
      ex.updateSymbolMetadata = vi.fn(async (symbol: string) => {
        ex.store!.fetchedLeverage = { [symbol]: { ...rails, marginType: MarginType.Isolated } };
      });
      await cmd.execute(ctx(['marginmode'], ex, adapter));
      expect(ex.updateSymbolMetadata).toHaveBeenCalledWith('BTCUSDT');
      expect(adapter.printInfo).toHaveBeenCalledWith('BTCUSDT: isolated');
    });

    it('says unknown rather than guessing', async () => {
      const adapter = makeAdapter();
      const r = await cmd.execute(ctx(['marginmode'], makeExchange(), adapter));
      expect(r.success).toBe(true);
      expect(adapter.printInfo).toHaveBeenCalledWith(expect.stringMatching(/BTCUSDT: margin mode unknown/));
    });

    it('surfaces a failed venue read', async () => {
      const ex = makeExchange();
      (ex.fetchLeverageForSymbol as ReturnType<typeof vi.fn>).mockRejectedValue(new Error('timeout'));
      const r = await cmd.execute(ctx(['marginmode'], ex));
      expect(r.success).toBe(false);
      expect(r.error).toBe('Failed to read BTCUSDT margin mode: timeout');
    });

    it('refuses a word that is neither a mode nor a symbol', async () => {
      const r = await cmd.execute(ctx(['marginmode', 'portfolio'], makeExchange()));
      expect(r.success).toBe(false);
      expect(r.error).toMatch(/'portfolio' is not cross, isolated or a loaded symbol/);
    });
  });

  describe('switch', () => {
    it('switches the focused symbol through changeMarginType(isolated, symbol)', async () => {
      const adapter = makeAdapter();
      const ex = makeExchange();
      const r = await cmd.execute(ctx(['marginmode', 'isolated'], ex, adapter));
      expect(r.success).toBe(true);
      expect(ex.changeMarginType).toHaveBeenCalledWith(true, 'BTCUSDT');
      expect(adapter.printSuccess).toHaveBeenCalledWith('BTCUSDT margin mode set to isolated');
    });

    it('switches a named symbol to cross, case-insensitively', async () => {
      const ex = makeExchange();
      await cmd.execute(ctx(['mmode', 'CROSS', 'ETHUSDT'], ex));
      expect(ex.changeMarginType).toHaveBeenCalledWith(false, 'ETHUSDT');
    });

    it('names an account-wide venue in the confirmation', async () => {
      const adapter = makeAdapter();
      await cmd.execute(ctx(['marginmode', 'cross'], makeExchange({ name: 'blofin' }), adapter));
      expect(adapter.printSuccess).toHaveBeenCalledWith(
        'BTCUSDT margin mode set to cross (BloFin applies it account-wide)',
      );
    });

    it('warns on an account-wide venue while positions are open', async () => {
      const adapter = makeAdapter();
      const ex = makeExchange({ name: 'blofin', positions: [pos({ symbol: 'ETHUSDT' })] });
      const r = await cmd.execute(ctx(['marginmode', 'cross'], ex, adapter));
      expect(r.success).toBe(true);
      expect(adapter.printWarning).toHaveBeenCalledWith(expect.stringMatching(/may keep their previous margin mode/));
    });

    it('does not call Lighter account-wide: its switch is per-market', async () => {
      const adapter = makeAdapter();
      await cmd.execute(ctx(['marginmode', 'isolated'], makeExchange({ name: 'lighter' }), adapter));
      expect(adapter.printSuccess).toHaveBeenCalledWith('BTCUSDT margin mode set to isolated');
    });

    it('names Bybit account-wide without the BloFin open-position warning', async () => {
      const adapter = makeAdapter();
      const ex = makeExchange({ name: 'bybit', positions: [pos({ symbol: 'ETHUSDT' })] });
      await cmd.execute(ctx(['marginmode', 'cross'], ex, adapter));
      expect(adapter.printSuccess).toHaveBeenCalledWith(
        'BTCUSDT margin mode set to cross (Bybit applies it account-wide)',
      );
      expect(adapter.printWarning).not.toHaveBeenCalled();
    });

    it('does not warn on a per-symbol venue', async () => {
      const adapter = makeAdapter();
      await cmd.execute(
        ctx(['marginmode', 'cross'], makeExchange({ positions: [pos({ symbol: 'ETHUSDT' })] }), adapter),
      );
      expect(adapter.printWarning).not.toHaveBeenCalled();
    });

    it('refuses a mode the venue does not offer, without calling it', async () => {
      const ex = makeExchange({ name: 'paradex' });
      const r = await cmd.execute(ctx(['marginmode', 'isolated'], ex));
      expect(r.success).toBe(false);
      expect(r.error).toBe('Paradex does not support isolated margin (supported: cross). Nothing was changed.');
      expect(ex.changeMarginType).not.toHaveBeenCalled();
    });

    it('refuses a spot market, which the engine would settle as a no-op', async () => {
      const ex = makeExchange({ name: 'hyperliquid' });
      ex.store!.markets!.push({ id: 'HFUN/USDC', symbol: 'HFUN/USDC', base: 'HFUN', quote: 'USDC', isSpot: true } as never);
      ex.store!.tickers!.push({ symbol: 'HFUN/USDC', last: 1 } as never);
      const r = await cmd.execute(ctx(['marginmode', 'isolated', 'HFUN/USDC'], ex));
      expect(r.success).toBe(false);
      expect(r.error).toBe('HFUN/USDC is a spot market, which has no margin mode. Nothing was changed.');
      expect(ex.changeMarginType).not.toHaveBeenCalled();
    });

    it('refuses cross on a cross-only venue while the position is still isolated', async () => {
      const ex = makeExchange({ name: 'woo', positions: [pos({ marginType: MarginType.Isolated })] });
      const r = await cmd.execute(ctx(['marginmode', 'cross'], ex));
      expect(r.success).toBe(false);
      expect(r.error).toBe(
        'BTCUSDT is on isolated margin, and WOO X cannot switch it through the API. Nothing was changed.',
      );
      expect(ex.changeMarginType).not.toHaveBeenCalled();
    });

    it('says there is nothing to switch on a single-mode venue already in that mode', async () => {
      const adapter = makeAdapter();
      const ex = makeExchange({ name: 'woo', positions: [pos({ marginType: MarginType.Cross })] });
      const r = await cmd.execute(ctx(['marginmode', 'cross'], ex, adapter));
      expect(r.success).toBe(true);
      expect(adapter.printInfo).toHaveBeenCalledWith(
        'BTCUSDT: WOO X supports only cross margin, so there is nothing to switch.',
      );
      expect(ex.changeMarginType).not.toHaveBeenCalled();
    });

    it('refuses when the exchange has no margin-mode setter', async () => {
      const ex = makeExchange();
      delete (ex as { changeMarginType?: unknown }).changeMarginType;
      const r = await cmd.execute(ctx(['marginmode', 'cross'], ex));
      expect(r.success).toBe(false);
      expect(r.error).toMatch(/does not support switching margin mode/);
    });

    it('surfaces a venue refusal (open position) with its reason', async () => {
      const ex = makeExchange({ positions: [pos()] });
      (ex.changeMarginType as ReturnType<typeof vi.fn>).mockRejectedValue(
        new Error('Margin type cannot be changed if there exists position.'),
      );
      const r = await cmd.execute(ctx(['marginmode', 'cross'], ex));
      expect(r.success).toBe(false);
      expect(r.error).toBe(
        'Failed to switch BTCUSDT to cross margin: Margin type cannot be changed if there exists position.',
      );
    });

    it('refuses an unknown symbol before any write', async () => {
      const ex = makeExchange();
      const r = await cmd.execute(ctx(['marginmode', 'cross', 'NOPEUSDT'], ex));
      expect(r.success).toBe(false);
      expect(r.error).toBe("Unknown symbol 'NOPEUSDT'. Nothing was changed.");
      expect(ex.changeMarginType).not.toHaveBeenCalled();
    });

    it('refuses trailing tokens before any write', async () => {
      const ex = makeExchange();
      const r = await cmd.execute(ctx(['marginmode', 'cross', 'ETHUSDT', 'now'], ex));
      expect(r.success).toBe(false);
      expect(ex.changeMarginType).not.toHaveBeenCalled();
    });

    it('does not write in simulation mode', async () => {
      const ex = makeExchange();
      const adapter = makeAdapter();
      const r = await cmd.execute(
        ctx(['marginmode', 'cross'], ex, adapter, { preprocessStore: { getSimulation: () => true } }),
      );
      expect(r.success).toBe(true);
      expect(ex.changeMarginType).not.toHaveBeenCalled();
    });
  });
});

describe('LeverageCommand margin-mode refusal', () => {
  it('points at marginmode', async () => {
    const ex = makeExchange();
    const r = await new LeverageCommand().execute(ctx(['lev', '50', 'isolated'], ex));
    expect(r.success).toBe(false);
    expect(r.error).toMatch(/use marginmode cross\|isolated \[SYMBOL\]/);
    expect(ex.changeMarginType).not.toHaveBeenCalled();
  });
});

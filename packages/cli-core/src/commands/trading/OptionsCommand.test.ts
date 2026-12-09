import { describe, expect, it, vi } from 'vitest';

import type {
  AccountGreeks,
  OptionChainQuery,
  OptionChainRow,
  OptionChainSummary,
} from '@tealstreet/safe-cex/src/types';

import type { CommandContext } from '../Command';
import { parseArgs } from '../parseArgs';
import type { ExchangeLike } from '../../types';
import { OptionsCommand } from './OptionsCommand';

const NEAR = Date.parse('2099-12-25T08:00:00Z');
const FAR = Date.parse('2100-01-29T08:00:00Z');

const CHAINS: OptionChainSummary[] = [
  {
    chain: 'BTCUSDT',
    underlying: 'BTC',
    index: 'BTCUSDT',
    premiumAsset: 'USDT',
    settleAsset: 'USDT',
    expiries: [NEAR, FAR],
  },
];

const row = (strike: number, right: 'call' | 'put'): OptionChainRow =>
  ({
    market: {
      symbol: `BTC-${strike}-${right[0].toUpperCase()}`,
      option: { underlying: 'BTC', expiry: NEAR, strike, right },
    },
    ticker: {
      symbol: `BTC-${strike}-${right[0].toUpperCase()}`,
      bid: 0,
      ask: 1_250,
      mark: 1_200,
      option: { markIv: 0.623, greeks: { delta: 0.41 } },
    },
  }) as unknown as OptionChainRow;

const GREEKS: AccountGreeks[] = [
  {
    underlying: 'BTC',
    delta: 0.4,
    gamma: null,
    vega: 12,
    theta: -3,
    rho: null,
    convention: 'bsQuote',
    units: 'per 1 BTC',
  },
];

const exchange = (over: Partial<ExchangeLike> = {}): ExchangeLike =>
  ({
    name: 'bybit',
    store: { markets: [], tickers: [] },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    fetchOptionChains: vi.fn(async () => CHAINS),
    fetchOptionChain: vi.fn(async (_query: OptionChainQuery) => [row(110_000, 'put'), row(100_000, 'call')]),
    fetchAccountGreeks: vi.fn(async () => GREEKS),
    ...over,
  }) as unknown as ExchangeLike;

const run = async (line: string, venue: ExchangeLike | null) => {
  const printed: string[] = [];
  const ctx = {
    raw: line,
    args: parseArgs(line),
    symbol: 'BTCUSDT',
    accountName: 'bybit-main',
    exchange: venue,
    adapter: {
      print: (lines: string[]) => printed.push(...lines),
      printInfo: (message: string) => printed.push(message),
      printError: (message: string) => printed.push(message),
      printSuccess: vi.fn(),
      printWarning: vi.fn(),
    },
  } as unknown as CommandContext;
  const result = await new OptionsCommand().execute(ctx);
  return { result, output: printed.join('\n') };
};

describe('options', () => {
  it('lists chains with their next expiry', async () => {
    const { result, output } = await run('options chains', exchange());
    expect(result.success).toBe(true);
    expect(output).toContain('BTCUSDT');
    expect(output).toContain('2099-12-25');
  });

  it('reads the nearest expiry when none is named, sorted by strike', async () => {
    const venue = exchange();
    const { result, output } = await run('options chain btc', venue);
    expect(result.success).toBe(true);
    expect(venue.fetchOptionChain).toHaveBeenCalledWith({ underlying: 'BTC', expiry: NEAR });
    expect(output).toContain('BTC expiring 2099-12-25 (2 markets)');
    expect(output.indexOf('BTC-100000-C')).toBeLessThan(output.indexOf('BTC-110000-P'));
    expect(output).toContain('62.3%');
  });

  it('matches a date to the listed expiry and passes the filters through', async () => {
    const venue = exchange();
    await run('options chain BTC --chain BTCUSDT --expiry 2100-01-29 --right put --min 90000 --max 120000', venue);
    expect(venue.fetchOptionChain).toHaveBeenCalledWith({
      underlying: 'BTC',
      chain: 'BTCUSDT',
      expiry: FAR,
      right: 'put',
      strikeMin: 90_000,
      strikeMax: 120_000,
    });
  });

  it('refuses a date with no listed expiry, naming the ones that exist', async () => {
    const { result } = await run('options chain BTC --expiry 2099-12-24', exchange());
    expect(result.success).toBe(false);
    expect(result.error).toContain('No listed expiry on 2099-12-24');
    expect(result.error).toContain('2099-12-25');
  });

  it('refuses an underlying with no chain', async () => {
    const { result } = await run('options chain DOGE', exchange());
    expect(result.error).toContain('No option chain for DOGE');
  });

  it('shows account greeks, an unpublished greek as a dash rather than zero', async () => {
    const { result, output } = await run('options greeks', exchange());
    expect(result.success).toBe(true);
    expect(output).toContain('bsQuote');
    expect(output).toMatch(/—/);
  });

  it("reports the venue's refusal on an account without options", async () => {
    const venue = exchange({
      fetchOptionChains: vi.fn(async () => {
        throw new Error('Option chains are not supported on binance');
      }),
    });
    const { result } = await run('options chains', venue);
    expect(result.error).toBe('Option chains are not supported on binance');
  });

  it('refuses when the exchange has no option reads at all', async () => {
    const { result } = await run('options greeks', exchange({ fetchAccountGreeks: undefined }));
    expect(result.error).toBe("account 'bybit-main' does not support account greeks");
  });

  it('prints usage for an unknown subcommand', async () => {
    const { result } = await run('options strikes', exchange());
    expect(result.error).toMatch(/^Usage:/);
  });

  it('refuses a filter flag with no value rather than dropping it', async () => {
    const venue = exchange();
    const { result } = await run('options chain BTC --right', venue);
    expect(result.error).toBe('--right needs a value');
    expect(venue.fetchOptionChain).not.toHaveBeenCalled();
  });
});

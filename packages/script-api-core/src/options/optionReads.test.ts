import { describe, expect, it, vi } from 'vitest';

import type { AccountGreeks, Market, OptionChainRow, OptionChainSummary, Ticker } from '@tealstreet/safe-cex/src/types';

import type { HostBindings, HostExchange } from '../adapter/HostBindings';
import { createCoreAdapter } from '../adapter/createCoreAdapter';
import { createMockAdapter } from '../__tests__/mockAdapter';
import { SEED } from '../__tests__/fixtures';
import type { Capabilities } from '../api/capabilities.types';
import { runScript, type ScriptRecord } from '../runtime/runScript';
import { CORE_API_VERSION } from '../version';

import { readAccountGreeks, readOptionChain, readOptionChains, toOptionChainQuery } from './optionReads';

const EXPIRY = 1_766_649_600_000;

const CHAIN: OptionChainSummary = {
  chain: 'BTCUSDT',
  underlying: 'BTC',
  index: 'BTCUSDT',
  premiumAsset: 'USDT',
  settleAsset: 'USDT',
  expiries: [EXPIRY],
};

const row = (strike: number): OptionChainRow => ({
  market: {
    symbol: `BTC-26DEC26-${strike}-C-USDT`,
    option: { underlying: 'BTC', expiry: EXPIRY, strike, right: 'call' },
  } as unknown as Market,
  ticker: { symbol: `BTC-26DEC26-${strike}-C-USDT`, mark: 1_200 } as unknown as Ticker,
});

const GREEKS: AccountGreeks = {
  underlying: 'BTC',
  delta: 0.4,
  gamma: null,
  vega: 12,
  theta: -3,
  rho: null,
  convention: 'bsQuote',
  units: 'per 1 BTC',
};

describe('toOptionChainQuery', () => {
  it('keeps only the set filters, trimmed', () => {
    expect(toOptionChainQuery({ underlying: ' BTC ', chain: '', expiry: EXPIRY, right: null, extra: 'x' })).toEqual({
      underlying: 'BTC',
      expiry: EXPIRY,
    });
  });

  it('reads each field once, so a getter cannot change what the venue sees', () => {
    let reads = 0;
    const query = toOptionChainQuery({
      get underlying() {
        reads += 1;
        return reads === 1 ? 'BTC' : 'ETH';
      },
    });
    expect(query.underlying).toBe('BTC');
    expect(query.underlying).toBe('BTC');
    expect(reads).toBe(1);
  });

  it.each([
    [{}, /"underlying" is required/],
    [{ underlying: 'BTC', right: 'straddle' }, /"right" must be one of/],
    [{ underlying: 'BTC', expiry: Number.NaN }, /"expiry" must be a finite number/],
    [{ underlying: 'BTC', strikeMin: 5, strikeMax: 4 }, /must not exceed/],
    [null, /must be an object/],
  ])('refuses %j', (input, message) => {
    expect(() => toOptionChainQuery(input)).toThrow(message);
  });
});

describe('the shared option reads', () => {
  it('ask the exchange and pass the query copy', async () => {
    const fetchOptionChain = vi.fn(async () => [row(100_000)]);
    const exchange = {
      fetchOptionChains: async () => [CHAIN],
      fetchOptionChain,
      fetchAccountGreeks: async () => [GREEKS],
    };
    await expect(readOptionChains(exchange, 'main')).resolves.toEqual([CHAIN]);
    await expect(readOptionChain(exchange, { underlying: 'BTC', right: 'call' }, 'main')).resolves.toHaveLength(1);
    expect(fetchOptionChain).toHaveBeenCalledWith({ underlying: 'BTC', right: 'call' });
    await expect(readAccountGreeks(exchange, 'main')).resolves.toEqual([GREEKS]);
  });

  it('refuse rather than answer empty when the host exchange has no option methods', async () => {
    await expect(readOptionChains({}, 'main')).rejects.toThrow("account 'main' does not support option chains");
    await expect(readOptionChain({}, { underlying: 'BTC' }, 'main')).rejects.toThrow(/does not support option chains/);
    await expect(readAccountGreeks({}, 'main')).rejects.toThrow(/does not support account greeks/);
  });

  it("propagate the venue's own refusal", async () => {
    const exchange = {
      fetchOptionChains: async () => {
        throw new Error('Option chains are not supported on binance');
      },
    };
    await expect(readOptionChains(exchange, 'main')).rejects.toThrow('Option chains are not supported on binance');
  });

  it('call the exchange as a method, so a class method keeps its receiver', async () => {
    class Venue {
      private readonly chains = [CHAIN];
      async fetchOptionChains(): Promise<OptionChainSummary[]> {
        return this.chains;
      }
    }
    await expect(readOptionChains(new Venue(), 'main')).resolves.toEqual([CHAIN]);
  });
});

describe('createCoreAdapter option reads', () => {
  const host = (exchange: HostExchange | undefined): HostBindings => ({
    getExchange: () => exchange,
    getStore: () => undefined,
    readActiveAccount: () => 'main',
    readActiveSymbol: () => 'BTCUSDT',
    readStreamingAccounts: () => ['main'],
    readAllAccounts: () => [{ name: 'main' }],
    readOrderbook: () => undefined,
  });

  it('answers from the account exchange', async () => {
    const adapter = createCoreAdapter(
      host({ fetchOptionChains: async () => [CHAIN], fetchAccountGreeks: async () => [GREEKS] }),
    );
    await expect(adapter.getOptionChains('main')).resolves.toEqual([CHAIN]);
    await expect(adapter.getAccountGreeks('main')).resolves.toEqual([GREEKS]);
  });

  it('serves the reads on a host that declines writes', async () => {
    const adapter = createCoreAdapter({
      ...host({ fetchOptionChains: async () => [CHAIN] }),
      writesRefusedReason: 'read-only host',
    });
    await expect(adapter.getOptionChains('main')).resolves.toEqual([CHAIN]);
  });

  it('refuses an account with no connection', async () => {
    await expect(createCoreAdapter(host(undefined)).getOptionChains('main')).rejects.toThrow(/not connected/);
  });
});

describe('option reads from a script', () => {
  const caps = (reads?: Capabilities['reads']): Capabilities => ({
    accounts: ['mybybit'],
    writes: [],
    idempotent: false,
    storage: { enabled: true, quotaBytes: 102_400 },
    ...(reads ? { reads } : {}),
  });

  const run = (code: string, capabilities: Capabilities) => {
    const script: ScriptRecord = {
      id: 'uuid-1',
      name: 'options',
      code,
      targets: ['core'],
      coreApiVersion: CORE_API_VERSION,
      capabilities,
    };
    const adapter = createMockAdapter({
      ...SEED,
      optionChains: { mybybit: [CHAIN] },
      optionRows: { mybybit: [row(100_000), row(110_000)] },
      accountGreeks: { mybybit: [GREEKS] },
    });
    return runScript(script, '', {
      adapter,
      transpile: async (src: string) => src,
      runtime: { mountedTargets: ['core'], coreApiVersion: CORE_API_VERSION },
      invokedFrom: 'cli',
    });
  };

  it('lists chains, reads one and reads account greeks on the resolved account', async () => {
    const result = await run(
      `
        const chains = await api.getOptionChains();
        const rows = await api.getOptionChain({ underlying: chains[0].underlying, expiry: chains[0].expiries[0] });
        const greeks = await api.getAccountGreeks();
        api.io.return({ chains: chains.length, rows: rows.length, delta: greeks[0].delta });
      `,
      caps(),
    );
    expect(result.error).toBeUndefined();
    expect(result.returnValue).toEqual({ chains: 1, rows: 2, delta: 0.4 });
  });

  it('is gated by the read allowlist like every other read', async () => {
    const result = await run(`api.io.return(await api.getOptionChain({ underlying: 'BTC' }));`, caps(['getTicker']));
    expect(result.ok).toBe(false);
    expect(result.error).toMatch(/getOptionChain/);
  });

  it('refuses an account outside the allowlist', async () => {
    const result = await run(`api.io.return(await api.getAccountGreeks({ account: 'other' }));`, caps());
    expect(result.ok).toBe(false);
    expect(result.error).toMatch(/not in script capabilities/);
  });
});

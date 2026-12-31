import type { CrossTradeConfig, CrossTradeCopier } from '@tealstreet/safe-cex/src/crossTrade/types';

import { afterEach, describe, it, expect, vi } from 'vitest';

import {
  collectAccountsToBoot,
  dropChaseConfigs,
  getCrossTradeDaemonStats,
  isCrossTradeDaemonRunning,
  runCrossTradeDaemon,
} from './cross-trade-daemon';
import { freshEnforcedRiskSnapshot } from './auto-stop/commands';

vi.mock('./auto-stop/commands', () => ({ freshEnforcedRiskSnapshot: vi.fn() }));
vi.mock('./config', async (original) => ({ ...(await original<object>()), listAccounts: () => [] }));
vi.mock('./cross-trade-heartbeat', async (original) => ({
  ...(await original<object>()),
  writeHeartbeat: vi.fn(),
  clearHeartbeat: vi.fn(),
}));
vi.mock('./audit-log', async (original) => ({ ...(await original<object>()), recordCrossTradeEvent: vi.fn() }));

const makeCopier = (overrides: Partial<CrossTradeCopier> = {}): CrossTradeCopier => ({
  enabled: true,
  account: 'c1',
  weight: 1,
  execution: 'Market',
  weightMode: 'Absolute',
  symbolMappings: {},
  ...overrides,
});

const makeCfg = (overrides: Partial<CrossTradeConfig> = {}): CrossTradeConfig => ({
  enabled: true,
  masterAccount: 'master',
  masterSymbol: undefined,
  masterWeight: 1,
  copiers: [makeCopier()],
  ...overrides,
});

describe('collectAccountsToBoot', () => {
  it('collects master + enabled copier accounts (deduped)', () => {
    const accounts = collectAccountsToBoot([
      makeCfg({ masterAccount: 'A', copiers: [makeCopier({ account: 'B' }), makeCopier({ account: 'C' })] }),
      makeCfg({ masterAccount: 'A', copiers: [makeCopier({ account: 'B' })] }),
    ]);
    expect([...accounts].sort()).toEqual(['A', 'B', 'C']);
  });

  it('skips disabled copiers', () => {
    const accounts = collectAccountsToBoot([
      makeCfg({
        masterAccount: 'A',
        copiers: [makeCopier({ account: 'B', enabled: false }), makeCopier({ account: 'C', enabled: true })],
      }),
    ]);
    expect([...accounts].sort()).toEqual(['A', 'C']);
  });

  it('skips copiers without an account', () => {
    const accounts = collectAccountsToBoot([
      makeCfg({
        masterAccount: 'A',
        copiers: [makeCopier({ account: undefined as unknown as string })],
      }),
    ]);
    expect([...accounts]).toEqual(['A']);
  });
});

describe('dropChaseConfigs', () => {
  it('keeps a config whose only copier is Market/LimitSlippage', () => {
    const { kept, dropped } = dropChaseConfigs([makeCfg()]);
    expect(kept).toHaveLength(1);
    expect(dropped).toBe(0);
  });

  it('strips a Chase copier in place, keeping siblings', () => {
    const { kept, dropped } = dropChaseConfigs([
      makeCfg({
        copiers: [makeCopier({ execution: 'Chase' }), makeCopier({ execution: 'Market', account: 'c2' })],
      }),
    ]);
    expect(kept).toHaveLength(1);
    expect(kept[0]?.copiers).toHaveLength(1);
    expect(kept[0]?.copiers[0]?.execution).toBe('Market');
    expect(dropped).toBe(1);
  });

  it('drops the whole config when every enabled copier is Chase', () => {
    const { kept, dropped } = dropChaseConfigs([
      makeCfg({
        copiers: [makeCopier({ execution: 'Chase' }), makeCopier({ execution: 'Chase', account: 'c2' })],
      }),
    ]);
    expect(kept).toHaveLength(0);
    expect(dropped).toBe(2);
  });

  it('does not count disabled Chase copiers as dropped', () => {
    const { kept, dropped } = dropChaseConfigs([
      makeCfg({
        copiers: [
          makeCopier({ execution: 'Chase', enabled: false }),
          makeCopier({ execution: 'Market', account: 'c2' }),
        ],
      }),
    ]);
    expect(kept).toHaveLength(1);
    expect(dropped).toBe(0);
  });
});

describe('daemon status helpers (no daemon running)', () => {
  it('isCrossTradeDaemonRunning reports false', () => {
    expect(isCrossTradeDaemonRunning()).toBe(false);
  });

  it('getCrossTradeDaemonStats reports empty', () => {
    expect(getCrossTradeDaemonStats()).toEqual({ running: false, configCount: 0 });
  });
});

describe('the enforced risk line at start (TEAL-1249)', () => {
  const NOTICE = 'Enforced risk mode is on, but copied trades are not limited by your max loss.';
  afterEach(() => vi.restoreAllMocks());

  /** Runs the engine until it is live, stops it, and returns what it printed. */
  const startAndStop = async (): Promise<string[]> => {
    const log = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const run = runCrossTradeDaemon({ configs: [makeCfg()] });
    await vi.waitFor(() => expect(isCrossTradeDaemonRunning()).toBe(true));
    // the signal handlers are attached in the same turn the engine goes live
    process.emit('SIGINT');
    await run;
    return log.mock.calls.map(([line]) => String(line));
  };

  it('prints once with the mode on', async () => {
    vi.mocked(freshEnforcedRiskSnapshot).mockResolvedValue({ settings: { enabled: true } } as never);
    const lines = await startAndStop();
    expect(lines.filter((line) => line.includes(NOTICE))).toHaveLength(1);
  });

  it.each([
    ['off', async () => ({ settings: { enabled: false } }) as never],
    ['never read', async () => null],
    [
      'unreadable, and the engine still starts',
      async () => {
        throw new Error('engine unavailable');
      },
    ],
  ])('prints nothing with the mode %s', async (_name, read) => {
    vi.mocked(freshEnforcedRiskSnapshot).mockImplementation(read);
    const lines = await startAndStop();
    expect(lines.some((line) => line.includes(NOTICE))).toBe(false);
    expect(lines.some((line) => line.includes('Cross-trade engine running'))).toBe(true);
  });
});

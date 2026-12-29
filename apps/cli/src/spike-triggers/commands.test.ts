import type { ExchangeLike } from '@tealstreet/cli-core';
import type { SpikeFirings, SpikeRule } from '@tealstreet/script-api-core/src/order/spikeTriggers/types';

import { beforeEach, describe, expect, it, vi } from 'vitest';

const server = vi.hoisted(() => ({
  rules: [] as unknown[],
  supported: true,
  ceiling: 0,
  firings: {} as SpikeFirings,
  autoStop: true,
  saves: 0,
}));
vi.mock('../auth', () => ({ getAuthState: vi.fn(() => ({ state: 'signed_in' })) }));
vi.mock('../config', () => ({
  getAccount: (name: string) =>
    ['main', 'away'].includes(name) ? { name, exchange: 'bybit', apiKey: `key-${name}` } : undefined,
}));
vi.mock('../auto-stop', () => ({ autoStopActive: () => server.autoStop }));
vi.mock('./claims', () => ({ readSpikeFirings: async () => server.firings }));
vi.mock('./index', () => ({ spikeStandings: () => new Map([['main', 'holder']]) }));
vi.mock('../enforced-risk-settings', () => ({
  refreshEnforcedRiskSettings: async () => undefined,
  readSpikeSettings: () => ({
    spikeTriggers: server.supported ? { rules: server.rules } : undefined,
    fatFingerCeiling: server.ceiling,
  }),
  saveSpikeTriggers: async (change: (stored: { rules: unknown[] }) => { rules: unknown[] } | string) => {
    const next = change({ rules: server.rules });
    if (typeof next === 'string') return { ok: false, message: next };
    server.saves += 1;
    server.rules = [...next.rules];
    return { ok: true };
  },
}));

import { getAuthState } from '../auth';
import { runSpikeCommand, spikeCommandWrites } from './commands';

const exchange = {
  name: 'bybit',
  engineCapabilities: { fillHistory: true },
  store: {
    markets: [
      { id: 'BTCUSDT', symbol: 'BTCUSDT', base: 'BTC', quote: 'USDT', precision: { amount: 0.001, price: 0.1 } },
      { id: 'ETHUSDT', symbol: 'ETHUSDT', base: 'ETH', quote: 'USDT', precision: { amount: 0.001, price: 0.1 } },
    ],
    tickers: [{ symbol: 'BTCUSDT', last: 100 }],
  },
} as unknown as ExchangeLike;

const run = async (args: string) => {
  const lines: string[] = [];
  const print = (text: string) => void lines.push(text);
  const out = { printInfo: print, printSuccess: print, printWarning: print, printError: print };
  const ok = await runSpikeCommand(out, args, {
    currentAccount: 'main',
    exchangeOf: (name) => (name === 'main' ? exchange : undefined),
  });
  return { ok, text: lines.join('\n') };
};
const stored = () => server.rules as SpikeRule[];
const ADD = 'add btc move 1% in 30s do close 50%';

beforeEach(() => {
  Object.assign(server, { rules: [], supported: true, ceiling: 0, firings: {}, autoStop: true, saves: 0 });
});

describe('spike add', () => {
  it('saves a new rule turned off, on the current account and its real symbol', async () => {
    const { ok, text } = await run(ADD);
    expect(ok).toBe(true);
    expect(stored()[0]).toMatchObject({ account: 'main', symbol: 'BTCUSDT', armed: false, repeat: { mode: 'once' } });
    expect(stored()[0].accountKey).toMatch(/^asl:/);
    expect(text).toContain('BTCUSDT moves 1% within 30s: close 50% (market)');
    expect(text).toContain('The rule is off');
  });

  it.each([
    ['add nope move 1% in 30s do close 50%', 'does not list'],
    ['add btc in 30s do close 50%', 'Type the price move'],
    ['add btc move 1% do close 50%', 'Type the time window'],
    ['add btc move 1% in 30s', 'Type what the rule does'],
    ['add btc move 1% in 5s do close 50%', '10 seconds to 15 minutes'],
    ['add btc move 1% in 30s do open buy 1 chase', 'can’t open a position'],
    ['add btc move 1% in 30s account away do close 50%', 'is not connected here'],
    ['add btc move 1% in 30s account nobody do close 50%', 'There is no account'],
  ])('refuses "%s" and saves nothing', async (typed, message) => {
    const { ok, text } = await run(typed);
    expect([ok, server.saves]).toEqual([false, 0]);
    expect(text).toContain(message);
  });

  it('allows one action where the exchange cannot confirm fills', async () => {
    Object.assign(exchange, { engineCapabilities: { fillHistory: false } });
    try {
      expect((await run(`${ADD} then close 100%`)).text).toContain('only one action');
      expect(server.saves).toBe(0);
      expect((await run(ADD)).ok).toBe(true);
    } finally {
      Object.assign(exchange, { engineCapabilities: { fillHistory: true } });
    }
  });

  it('saves and arms several actions only once the exchange has loaded, and says so', async () => {
    await run(`${ADD} then close 100%`);
    const { id, updatedAt } = stored()[0];
    const saves = server.saves;
    Object.assign(exchange, { engineCapabilities: undefined });
    try {
      for (const typed of [`${ADD} then close 100%`, `arm ${(id as string).slice(0, 8)}`])
        expect(await run(typed)).toMatchObject({ ok: false, text: expect.stringContaining('Connecting to exchange') });
      expect([server.saves, stored()[0].updatedAt]).toEqual([saves, updatedAt]);
      expect((await run(ADD)).ok).toBe(true);
    } finally {
      Object.assign(exchange, { engineCapabilities: { fillHistory: true } });
    }
  });

  it('says why a stored rule with several actions is not running there, and what to do', async () => {
    await run(`${ADD} then close 100%`);
    await run(`arm ${(stored()[0].id as string).slice(0, 8)}`);
    expect((await run('')).text).not.toContain('not running');
    Object.assign(exchange, { engineCapabilities: { fillHistory: false } });
    try {
      expect((await run('')).text).toContain(
        'not running. This exchange can’t confirm order fills, so a rule here can have only one action. Keep one, or make a separate rule for each.',
      );
    } finally {
      Object.assign(exchange, { engineCapabilities: { fillHistory: true } });
    }
    server.rules = stored().map((rule) => ({ ...rule, account: 'away' }));
    expect((await run('')).text).toContain('away is not connected here to check');
  });

  it('stops at the most rules an account may have, and keeps rules it cannot read', async () => {
    const newer = { id: 'newer', futureField: true };
    server.rules = [newer];
    await run(ADD);
    expect(server.rules[0]).toBe(newer);
    server.rules = Array.from({ length: 20 }, (_, i) => ({ ...stored()[1], id: `rule-${i}` }));
    expect((await run(ADD)).text).toContain('already has 20 rules');
  });
});

describe('spike edit, arm, disarm and remove', () => {
  beforeEach(async () => {
    await run('add btc move 1% in 30s name dip do close 50%');
  });

  it('turns a rule on and off', async () => {
    const { ok, text } = await run('arm dip');
    expect(ok).toBe(true);
    expect(text).toContain('It places real orders on main without asking again');
    expect(stored()[0]).toMatchObject({ armed: true, armedAt: expect.any(Number) });
    expect((await run('arm dip')).text).toContain('already on');
    await run(`disarm ${stored()[0].id.slice(0, 8)}`);
    expect(stored()[0].armed).toBe(false);
  });

  it('turns a rule that fired on again, as a new arming', async () => {
    await run('arm dip');
    const { id, armedAt } = stored()[0];
    server.firings = { [id]: [{ id: 'f1', armedAt: armedAt as number, firedAt: 5, host: 'cli-1' }] };
    expect((await run('arm dip')).ok).toBe(true);
    expect(stored()[0].armedAt).toBeGreaterThan(armedAt as number);
  });

  it('changes only what was typed, and turns the rule off', async () => {
    await run('arm dip');
    const before = stored()[0];
    const { text } = await run('edit dip in 1m up');
    expect(stored()[0]).toMatchObject({
      id: before.id,
      name: 'dip',
      armed: false,
      trigger: { ...before.trigger, windowMs: 60_000, direction: 'up' },
      actions: before.actions,
    });
    expect(text).toContain('The rule is off now');
  });

  it('refuses to arm an opening without Auto SL or above the fat finger limit', async () => {
    await run('edit dip do open buy 2');
    server.autoStop = false;
    expect((await run('arm dip')).text).toContain('Turn on Auto stop loss');
    server.autoStop = true;
    server.ceiling = 150;
    expect((await run('arm dip')).text).toContain('fat finger limit of $150');
    server.ceiling = 250;
    expect((await run('arm dip')).ok).toBe(true);
  });

  it('removes a rule, one it cannot read included', async () => {
    server.rules = [...server.rules, { id: 'newer-rule' }];
    expect((await run('arm newer')).text).toContain('Update the CLI');
    await run('remove newer');
    await run('remove dip');
    expect(server.rules).toEqual([]);
    expect((await run('remove dip')).ok).toBe(false);
  });

  it('asks for more of the id when it fits several', async () => {
    server.rules = ['abc1', 'abc2'].map((id) => ({ ...stored()[0], id, name: undefined }));
    expect((await run('disarm abc')).text).toContain('matches 2 rules');
  });
});

describe('spike list', () => {
  it('shows the rules, their firings with who fired them, and who runs them', async () => {
    await run('add btc move 1% in 30s name dip do close 50%');
    await run('arm dip');
    const { id, armedAt } = stored()[0];
    server.firings = {
      [id]: [{ id: 'f1', armedAt: armedAt as number, firedAt: 5, host: 'cli-1' }],
      gone: [{ id: 'f0', armedAt: 1, firedAt: 9, host: 'web-1' }],
    };
    const { ok, text } = await run('');
    expect(ok).toBe(true);
    expect(text).toMatch(/dip \(\w{8}\) \[main\] fired at/);
    expect(text).toMatch(/gone \(web\)[\s\S]*dip \(\w{8}\) \(CLI\)/);
    expect(text).toContain('main: this CLI runs its rules');
  });

  it('says so when the server or the login cannot serve them', async () => {
    server.supported = false;
    expect(await run('list')).toMatchObject({ ok: false, text: expect.stringContaining('does not serve spike rules') });
    vi.mocked(getAuthState).mockReturnValueOnce({ state: 'not_logged_in' } as ReturnType<typeof getAuthState>);
    expect((await run('list')).text).toContain('Not logged in');
  });
});

it('only list and help leave the synced rules alone', () => {
  expect(['', ' list', ' help'].map(spikeCommandWrites)).toEqual([false, false, false]);
  expect([' add x', ' ARM x', ' disarm x', ' remove x', ' edit x'].every(spikeCommandWrites)).toBe(true);
});

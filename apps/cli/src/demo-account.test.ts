import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { ExchangeAccountConfig } from './config';

const state = vi.hoisted(() => ({
  accounts: [] as ExchangeAccountConfig[],
  defaultAccount: undefined as string | undefined,
  epoch: 1,
  saveError: undefined as Error | undefined,
}));

vi.mock('./auth', () => ({ getAuthState: vi.fn(), getProxyTokenFromConfig: vi.fn() }));
vi.mock('./storage-context', () => ({
  getStorageEpoch: () => state.epoch,
  assertStorageSession: (expected: number) => {
    if (expected !== state.epoch) throw new Error('login changed');
  },
}));
vi.mock('./config', () => ({
  listAccounts: () => state.accounts,
  loadConfig: () => state,
  addAccount: (account: ExchangeAccountConfig) => {
    if (state.saveError) throw state.saveError;
    state.accounts.push(account);
    if (state.accounts.length === 1) state.defaultAccount = account.name;
  },
  updateAccount: (name: string, updates: Partial<ExchangeAccountConfig>) =>
    Object.assign(
      state.accounts.find((account) => account.name === name)!,
      updates,
    ),
  setDefaultAccount: (name: string) => (state.defaultAccount = name),
}));

import { DEMO_ACCOUNT_NAME } from '@tealstreet/safe-cex/src/accounts/demoAccount';
import { getAuthState, getProxyTokenFromConfig } from './auth';
import { openDemoAccount } from './demo-account';

const fetchMock = vi.fn();
const minted = (apiKey = 'demo-key') => new Response(JSON.stringify({ apiKey, apiSecret: 'demo-secret' }));
const real = (name: string): ExchangeAccountConfig => ({ name, exchange: 'bybit', apiKey: 'real', apiSecret: 'real' });

beforeEach(() => {
  Object.assign(state, { accounts: [], defaultAccount: undefined, epoch: 1, saveError: undefined });
  fetchMock.mockReset().mockImplementation(async () => minted());
  vi.stubGlobal('fetch', fetchMock);
  vi.mocked(getAuthState).mockReturnValue({ state: 'signed_in', userId: 'user-1' });
  vi.mocked(getProxyTokenFromConfig).mockReturnValue('login-token');
});

describe('account demo', () => {
  it('mints with the CLI login and saves the key under the name the web app uses', async () => {
    await expect(openDemoAccount()).resolves.toEqual({
      ok: true,
      name: DEMO_ACCOUNT_NAME,
      created: true,
      isDefault: true,
    });
    expect(fetchMock).toHaveBeenCalledWith(
      expect.stringMatching(/\/v1\/account$/),
      expect.objectContaining({ method: 'POST', headers: { Authorization: 'Bearer login-token' } }),
    );
    expect(state.accounts).toMatchObject([
      { name: DEMO_ACCOUNT_NAME, exchange: 'paper', apiKey: 'demo-key', apiSecret: 'demo-secret' },
    ]);
  });

  it('refreshes the demo account already saved, under its own name', async () => {
    state.accounts = [real('main'), { ...real('Paper trading'), exchange: 'paper' }];
    await expect(openDemoAccount()).resolves.toMatchObject({ name: 'Paper trading', created: false });
    expect(state.accounts).toHaveLength(2);
    expect(state.accounts[1]).toMatchObject({ apiKey: 'demo-key', apiSecret: 'demo-secret' });
  });

  it('never replaces a real account that holds the name, and keeps the default unless asked', async () => {
    state.accounts = [real('tealstreet demo')];
    state.defaultAccount = 'tealstreet demo';
    await expect(openDemoAccount()).resolves.toMatchObject({ name: 'Tealstreet Demo 2', isDefault: false });
    expect(state.accounts[0].apiKey).toBe('real');
    await expect(openDemoAccount({ setDefault: true })).resolves.toMatchObject({
      name: 'Tealstreet Demo 2',
      isDefault: true,
    });
  });

  it.each(['not_logged_in', 'expired'] as const)('asks for a login when %s, without a request', async (login) => {
    vi.mocked(getAuthState).mockReturnValue({ state: login });
    await expect(openDemoAccount()).resolves.toEqual({
      ok: false,
      error: 'Sign in to use the demo account. Run: tealstreet login',
    });
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('saves nothing when the service refuses or the login changed meanwhile', async () => {
    fetchMock.mockRejectedValueOnce(new TypeError('offline'));
    await expect(openDemoAccount()).resolves.toMatchObject({ ok: false });
    fetchMock.mockImplementationOnce(async () => {
      state.epoch = 2;
      return minted();
    });
    await expect(openDemoAccount()).resolves.toEqual({ ok: false, error: 'login changed' });
    expect(state.accounts).toEqual([]);
  });

  it('reports a failed save instead of throwing past the command', async () => {
    state.saveError = new Error('EACCES: permission denied');
    await expect(openDemoAccount()).resolves.toEqual({ ok: false, error: 'EACCES: permission denied' });
  });
});

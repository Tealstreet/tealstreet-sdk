import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('./auth', () => ({
  getAuthState: vi.fn(),
  getProxyTokenFromConfig: vi.fn(),
  getTealstreetApiBaseUrl: vi.fn(() => 'http://localhost:3000'),
}));

import { rmSync } from 'node:fs';

import { setEnforcedRiskPolicy } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import { getAuthState, getProxyTokenFromConfig } from './auth';
import {
  __resetEnforcedRiskSettingsForTest,
  CRITICAL_BASE_HEADER,
  enforcedRiskSettingsCurrent,
  noteEnforcedRiskRevisionPushed,
  readEnforcedRiskSettings,
  readEnforcedRiskSnapshot,
  refreshEnforcedRiskSettings,
  refreshEnforcedRiskSettingsIfStale,
  setAutoStopLoss,
} from './enforced-risk-settings';
import { getStoragePath } from './storage-context';

/** TEAL-471: the CLI reads the synced setting through its own login, and an outage never switches it off. */

const enabledBody = {
  enforcedRiskMode: { enabled: true, maxLoss: { kind: 'amount', value: 50 }, bufferBps: 5, accountOverrides: {} },
  enforcedRiskPlannedStops: { main: { BTCUSDT: { long: 59_000 } } },
};

/** Stands in for the crate's `withEnforcedRiskDefaults` (the defaults themselves are the crate's, tested there). */
const crateDefaults = vi.fn((raw: unknown) => ({ enabled: false, ...((raw as object | null) ?? {}) }));

const fetchMock = vi.fn();
const originalFetch = global.fetch;

beforeEach(() => {
  rmSync(getStoragePath('enforced-risk.json'), { force: true });
  fetchMock.mockReset();
  __resetEnforcedRiskSettingsForTest();
  global.fetch = fetchMock as unknown as typeof fetch;
  crateDefaults.mockClear();
  setEnforcedRiskPolicy((op, input) =>
    op === 'withEnforcedRiskDefaults'
      ? JSON.stringify({ ok: crateDefaults(JSON.parse(input)) })
      : JSON.stringify({ error: `unexpected op ${op}` }),
  );
  vi.mocked(getAuthState).mockReturnValue({ state: 'signed_in', userId: 'user-1' });
  vi.mocked(getProxyTokenFromConfig).mockReturnValue('proxy-token');
});

afterEach(() => {
  global.fetch = originalFetch;
});

describe('enforced risk setting', () => {
  it('is off until a read for this user succeeds', () => {
    expect(readEnforcedRiskSettings()).toEqual({ status: 'off' });
  });

  it('reads the setting with the CLI login token and applies the crate defaults', async () => {
    fetchMock.mockResolvedValue(new Response(JSON.stringify(enabledBody), { status: 200 }));
    await refreshEnforcedRiskSettings();
    expect(fetchMock).toHaveBeenCalledWith(
      'http://localhost:3000/api/cli/enforced-risk',
      expect.objectContaining({ headers: { authorization: 'Bearer proxy-token' } }),
    );
    const read = readEnforcedRiskSettings();
    expect(read.status).toBe('known');
    if (read.status !== 'known') return;
    expect(read.settings.enabled).toBe(true);
    expect((read.settings as unknown as Record<string, unknown>).maxLoss).toEqual({ kind: 'amount', value: 50 });
    expect(read.plannedStops).toEqual(enabledBody.enforcedRiskPlannedStops);
    expect(crateDefaults).toHaveBeenCalledWith(enabledBody.enforcedRiskMode);
  });

  it('keeps the Auto SL exclusions and the critical revision beside the mode', async () => {
    const excluded = { main: { BTCUSDT: { long: true } } };
    fetchMock.mockResolvedValue(
      new Response(JSON.stringify({ ...enabledBody, enforcedRiskAutoStopExcluded: excluded, revision: 7 }), {
        status: 200,
      }),
    );
    await refreshEnforcedRiskSettings();
    __resetEnforcedRiskSettingsForTest();
    const snapshot = readEnforcedRiskSnapshot();
    expect(snapshot?.excluded).toEqual(excluded);
    expect(snapshot?.revision).toBe(7);
  });

  it('is not current for Auto SL while a pushed revision is newer than the read, or the read is a minute old', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    try {
      fetchMock.mockResolvedValue(new Response(JSON.stringify({ ...enabledBody, revision: 3 }), { status: 200 }));
      await refreshEnforcedRiskSettings();
      expect(enforcedRiskSettingsCurrent()).toBe(true);
      let answer: (response: Response) => void = () => {};
      fetchMock.mockImplementation(() => new Promise<Response>((resolve) => (answer = resolve)));
      noteEnforcedRiskRevisionPushed(4);
      expect(enforcedRiskSettingsCurrent()).toBe(false);
      answer(new Response(JSON.stringify({ ...enabledBody, revision: 4 }), { status: 200 }));
      await refreshEnforcedRiskSettings();
      await vi.waitFor(() => expect(enforcedRiskSettingsCurrent()).toBe(true));
      vi.setSystemTime(Date.now() + 61_000);
      expect(enforcedRiskSettingsCurrent()).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it('turns Auto SL on through the PATCH route, naming the revision it was based on', async () => {
    fetchMock.mockResolvedValueOnce(new Response(JSON.stringify({ ...enabledBody, revision: 9 }), { status: 200 }));
    await refreshEnforcedRiskSettings();
    fetchMock.mockResolvedValueOnce(
      new Response(
        JSON.stringify({
          ...enabledBody,
          enforcedRiskMode: { ...enabledBody.enforcedRiskMode, autoStopLoss: true },
          revision: 10,
        }),
        { status: 200 },
      ),
    );
    await expect(setAutoStopLoss(true)).resolves.toEqual({ ok: true });
    const [url, init] = fetchMock.mock.calls[1] as [string, RequestInit];
    expect(url).toBe('http://localhost:3000/api/cli/enforced-risk');
    expect(init.method).toBe('PATCH');
    expect(JSON.parse(String(init.body))).toEqual({ autoStopLoss: true });
    expect((init.headers as Record<string, string>)[CRITICAL_BASE_HEADER]).toBe('9');
    expect(readEnforcedRiskSnapshot()?.settings.autoStopLoss).toBe(true);
  });

  it('says plainly when the server cannot change Auto SL yet (404)', async () => {
    fetchMock.mockResolvedValueOnce(new Response(JSON.stringify(enabledBody), { status: 200 }));
    await refreshEnforcedRiskSettings();
    fetchMock.mockResolvedValueOnce(new Response('not found', { status: 404 }));
    const result = await setAutoStopLoss(false);
    expect(result.ok).toBe(false);
    expect(!result.ok && result.message).toMatch(/cannot change Auto SL from the CLI yet/);
  });

  it('keeps the last good read through a failed read, an outage and an expired login', async () => {
    fetchMock.mockResolvedValueOnce(new Response(JSON.stringify(enabledBody), { status: 200 }));
    await refreshEnforcedRiskSettings();
    fetchMock.mockResolvedValueOnce(new Response('nope', { status: 503 }));
    await refreshEnforcedRiskSettings();
    fetchMock.mockRejectedValueOnce(new Error('network down'));
    await refreshEnforcedRiskSettings();
    vi.mocked(getAuthState).mockReturnValue({ state: 'expired', userId: 'user-1' });
    await refreshEnforcedRiskSettings();
    const read = readEnforcedRiskSettings();
    expect(read.status === 'known' && read.settings.enabled).toBe(true);
  });

  it('follows the server when the mode is turned off', async () => {
    fetchMock.mockResolvedValueOnce(new Response(JSON.stringify(enabledBody), { status: 200 }));
    await refreshEnforcedRiskSettings();
    fetchMock.mockResolvedValueOnce(
      new Response(JSON.stringify({ ...enabledBody, enforcedRiskMode: { enabled: false } }), { status: 200 }),
    );
    await refreshEnforcedRiskSettings();
    const read = readEnforcedRiskSettings();
    expect(read.status === 'known' && read.settings.enabled).toBe(false);
  });

  it('warns once, not only in the log, while the server does not publish the setting (404)', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    fetchMock.mockResolvedValue(new Response('not found', { status: 404 }));
    await refreshEnforcedRiskSettings();
    await refreshEnforcedRiskSettings();
    expect(warn).toHaveBeenCalledTimes(1);
    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/not enforced until a read succeeds/));
    expect(readEnforcedRiskSettings()).toEqual({ status: 'off' });
    warn.mockRestore();
  });

  it('warns when an expired login has never read the setting', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    vi.mocked(getAuthState).mockReturnValue({ state: 'expired', userId: 'user-1' });
    await refreshEnforcedRiskSettings();
    expect(fetchMock).not.toHaveBeenCalled();
    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/login has expired/));
    warn.mockRestore();
  });

  it('waits for the first read, then never waits on a later one while a read finished recently', async () => {
    let answer: (response: Response) => void = () => {};
    fetchMock.mockImplementation(() => new Promise<Response>((resolve) => (answer = resolve)));
    const first = refreshEnforcedRiskSettings();
    let waited = false;
    const command = refreshEnforcedRiskSettingsIfStale().then(() => (waited = true));
    await Promise.resolve();
    expect(waited).toBe(false);
    answer(new Response(JSON.stringify(enabledBody), { status: 200 }));
    await first;
    await command;
    expect(waited).toBe(true);
    // a background read that hangs: the next command uses the read that just finished
    void refreshEnforcedRiskSettings();
    let next = false;
    await refreshEnforcedRiskSettingsIfStale().then(() => (next = true));
    expect(next).toBe(true);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('reads again before a command once the last read is older than the max age', async () => {
    vi.useFakeTimers({ toFake: ['Date'] });
    try {
      fetchMock.mockResolvedValue(new Response(JSON.stringify(enabledBody), { status: 200 }));
      await refreshEnforcedRiskSettingsIfStale();
      await refreshEnforcedRiskSettingsIfStale();
      expect(fetchMock).toHaveBeenCalledTimes(1);
      vi.setSystemTime(Date.now() + 31_000);
      fetchMock.mockResolvedValue(new Response(JSON.stringify(enabledBody), { status: 200 }));
      await refreshEnforcedRiskSettingsIfStale();
      expect(fetchMock).toHaveBeenCalledTimes(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it('is off when signed out, and never reads without a login', async () => {
    vi.mocked(getAuthState).mockReturnValue({ state: 'not_logged_in' });
    vi.mocked(getProxyTokenFromConfig).mockReturnValue(null);
    await refreshEnforcedRiskSettings();
    expect(fetchMock).not.toHaveBeenCalled();
    expect(readEnforcedRiskSettings()).toEqual({ status: 'off' });
  });
});

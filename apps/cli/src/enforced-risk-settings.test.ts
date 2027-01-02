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
  confirmEnforcedRiskSettings,
  CRITICAL_BASE_HEADER,
  enforcedRiskSettingsConfirmed,
  enforcedRiskSettingsCurrent,
  noteEnforcedRiskRevisionPushed,
  noteEnforcedRiskSettingsLink,
  noteEnforcedRiskSettingsResync,
  readEnforcedRiskSettings,
  readEnforcedRiskSnapshot,
  refreshEnforcedRiskSettings,
  refreshEnforcedRiskSettingsIfStale,
  requestEnforcedRiskReadAfterNow,
  enforcedRiskSettingsReadSeq,
  writeAutoStopExcludedForget,
  writeAutoStopFrozen,
  disableAutoStopLoss,
  readSpikeSettings,
  saveSpikeTriggers,
} from './enforced-risk-settings';
import { getStoragePath, runInStorageSession, selectStorageOwner } from './storage-context';

/** TEAL-471: the CLI reads the synced setting through its own login, and an outage never switches it off. */

const enabledBody = {
  enforcedRiskMode: {
    enabled: true,
    maxLoss: { kind: 'amount', value: 50 },
    bufferBps: 5,
    minStopDistancePct: 1.25,
    accountOverrides: {},
  },
  enforcedRiskPlannedStops: { main: { BTCUSDT: { long: 59_000 } } },
  enforcedRiskAutoStopExcluded: {},
  enforcedRiskAutoStopOwned: { fresh: true },
  enforcedRiskAutoStopFrozen: {},
};

/** Stands in for the crate's `withEnforcedRiskDefaults` (the defaults themselves are the crate's, tested there). */
const crateDefaults = vi.fn((raw: unknown) => ({ enabled: false, ...((raw as object | null) ?? {}) }));

const fetchMock = vi.fn();
const originalFetch = global.fetch;

beforeEach(() => {
  selectStorageOwner('user-1');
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
      expect.objectContaining({ headers: expect.objectContaining({ authorization: 'Bearer proxy-token' }) }),
    );
    const read = readEnforcedRiskSettings();
    expect(read.status).toBe('known');
    if (read.status !== 'known') return;
    expect(read.settings.enabled).toBe(true);
    const stored = read.settings as unknown as Record<string, unknown>;
    expect(stored.maxLoss).toEqual({ kind: 'amount', value: 50 });
    expect(stored.minStopDistancePct).toBe(1.25);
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
    expect(snapshot?.owned).toEqual({ fresh: true });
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

  describe('the last check before Auto SL sends a stop (TEAL-1054)', () => {
    const body = { ...enabledBody, revision: 4 };
    const readThen = async (ms: number) => {
      vi.useFakeTimers();
      fetchMock.mockResolvedValueOnce(Response.json(body));
      await refreshEnforcedRiskSettings();
      expect(enforcedRiskSettingsConfirmed()).toBe(true);
      await vi.advanceTimersByTimeAsync(ms);
      fetchMock.mockClear();
    };
    /** How long the check took. */
    const check = async () => {
      const from = Date.now();
      let took: number | undefined;
      void confirmEnforcedRiskSettings().then(() => (took = Date.now() - from));
      for (let t = 0; t < 1_500 && took === undefined; t += 50) await vi.advanceTimersByTimeAsync(50);
      return took;
    };
    afterEach(() => void vi.useRealTimers());

    it('a read under 2 s old is not asked for again', async () => {
      await readThen(1_900);
      expect(await check()).toBe(0);
      expect(fetchMock).not.toHaveBeenCalled();
    });

    it('an older one is, and its answer counts', async () => {
      await readThen(10_000);
      fetchMock.mockResolvedValueOnce(Response.json(body));
      expect(enforcedRiskSettingsConfirmed()).toBe(false);
      await check();
      expect(fetchMock).toHaveBeenCalledTimes(1);
      expect(enforcedRiskSettingsConfirmed()).toBe(true);
    });

    it.each([
      ['a live link vouches for a read under a minute old', true, 50_000, true],
      ['not for an older one', true, 61_000, false],
      ['and nothing does with the link down', false, 5_000, false],
    ])('with no answer for 1 s, %s', async (_rule, link, age, allowed) => {
      noteEnforcedRiskSettingsLink(link);
      await readThen(age);
      fetchMock.mockImplementation(() => new Promise(() => undefined));
      expect(await check()).toBeLessThanOrEqual(1_000);
      expect(enforcedRiskSettingsConfirmed()).toBe(allowed);
      // what openings and spike rules go by is as it was: their own age limit, never this check
      expect(enforcedRiskSettingsCurrent()).toBe(age <= 60_000);
    });

    it('a read that lands after that lifts the hold', async () => {
      await readThen(5_000);
      fetchMock.mockRejectedValueOnce(new Error('offline'));
      await check();
      expect(enforcedRiskSettingsConfirmed()).toBe(false);
      // asking again while held waits for nothing
      fetchMock.mockRejectedValueOnce(new Error('offline'));
      expect(await check()).toBe(0);
      await vi.advanceTimersByTimeAsync(10);
      fetchMock.mockResolvedValueOnce(Response.json(body));
      await refreshEnforcedRiskSettings();
      expect(enforcedRiskSettingsConfirmed()).toBe(true);
    });
  });

  it('is not current for Auto SL when the server does not send the frozen max loss record', async () => {
    const { enforcedRiskAutoStopFrozen: _omitted, ...withoutFrozen } = enabledBody;
    fetchMock.mockResolvedValueOnce(Response.json(withoutFrozen));
    await refreshEnforcedRiskSettings();
    expect(enforcedRiskSettingsCurrent()).toBe(false);
  });

  it('answers a read sent after a grant even while an older read is still out', async () => {
    let answer: (response: Response) => void = () => {};
    fetchMock.mockImplementationOnce(() => new Promise<Response>((resolve) => (answer = resolve)));
    const older = refreshEnforcedRiskSettings();
    const target = requestEnforcedRiskReadAfterNow();
    fetchMock.mockResolvedValueOnce(Response.json(enabledBody));
    answer(Response.json(enabledBody));
    await older;
    expect(enforcedRiskSettingsReadSeq()).toBeLessThan(target);
    await vi.waitFor(() => expect(enforcedRiskSettingsReadSeq()).toBeGreaterThanOrEqual(target));
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('never replaces a newer read with an older answer under the same revision', async () => {
    const frozen = { main: { BTCUSDT: { long: { value: 250, from: { kind: 'amount', value: 250 } } } } };
    let answerPatch: (response: Response) => void = () => {};
    fetchMock.mockImplementationOnce(() => new Promise<Response>((resolve) => (answerPatch = resolve)));
    const write = writeAutoStopFrozen({ main: { BTCUSDT: { long: null } } }, 0);
    fetchMock.mockResolvedValueOnce(Response.json({ ...enabledBody, revision: 3, enforcedRiskAutoStopFrozen: frozen }));
    await refreshEnforcedRiskSettings();
    const installed = enforcedRiskSettingsReadSeq();
    answerPatch(Response.json({ ...enabledBody, revision: 3, enforcedRiskAutoStopFrozen: {} }));
    await write;
    expect(readEnforcedRiskSnapshot()?.frozen).toEqual(frozen);
    expect(enforcedRiskSettingsReadSeq()).toBe(installed);
  });

  it('stays behind a revision pushed while a resync read is out, until a read reaches it', async () => {
    fetchMock.mockResolvedValueOnce(Response.json({ ...enabledBody, revision: 6 }));
    await refreshEnforcedRiskSettings();
    let answer: (response: Response) => void = () => {};
    fetchMock.mockImplementationOnce(() => new Promise<Response>((resolve) => (answer = resolve)));
    noteEnforcedRiskSettingsResync();
    noteEnforcedRiskRevisionPushed(8);
    let answerNext: (response: Response) => void = () => {};
    fetchMock.mockImplementationOnce(() => new Promise<Response>((resolve) => (answerNext = resolve)));
    answer(Response.json({ ...enabledBody, revision: 7 }));
    await vi.waitFor(() => expect(readEnforcedRiskSnapshot()?.revision).toBe(7));
    // the resync is answered, but revision 8 is not: no write may go out on 7
    expect(enforcedRiskSettingsCurrent()).toBe(false);
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(3));
    answerNext(Response.json({ ...enabledBody, revision: 8 }));
    await vi.waitFor(() => expect(enforcedRiskSettingsCurrent()).toBe(true));
    expect(readEnforcedRiskSnapshot()?.revision).toBe(8);
  });

  it('PATCHes the frozen change with the base counter, and reads the counter it produced', async () => {
    const frozen = { main: { BTCUSDT: { long: { maxLoss: 50, frozenAt: 1 } } } };
    fetchMock.mockResolvedValueOnce(
      Response.json({
        ...enabledBody,
        enforcedRiskAutoStopFrozen: frozen,
        enforcedRiskAutoStopFrozenRevision: 4,
        frozenConflicts: [],
        frozenRevision: 4,
      }),
    );
    await expect(writeAutoStopFrozen(frozen, 3)).resolves.toEqual({
      conflicts: [],
      frozenRevision: 4,
      seq: expect.any(Number),
    });
    const [, init] = fetchMock.mock.calls[0] as [string, RequestInit];
    expect(init.method).toBe('PATCH');
    // the base is a JSON number, and no expected sides are sent
    expect(JSON.parse(init.body as string)).toEqual({
      enforcedRiskAutoStopFrozen: frozen,
      enforcedRiskAutoStopFrozenBase: 3,
    });
    expect(readEnforcedRiskSnapshot()).toMatchObject({ frozen, frozenRevision: 4 });
    // the record moved since the base: every side is named, and the current counter comes back
    fetchMock.mockResolvedValueOnce(
      Response.json({
        ...enabledBody,
        enforcedRiskAutoStopFrozenRevision: 6,
        frozenConflicts: [['main', 'BTCUSDT', 'long'], 'junk'],
        frozenRevision: 6,
      }),
    );
    await expect(writeAutoStopFrozen(frozen, 4)).resolves.toEqual({
      conflicts: [['main', 'BTCUSDT', 'long']],
      frozenRevision: 6,
      seq: expect.any(Number),
    });
    fetchMock.mockResolvedValueOnce(new Response('too large', { status: 413 }));
    await expect(writeAutoStopFrozen(frozen, 6)).resolves.toBe('refused');
    fetchMock.mockResolvedValueOnce(new Response('unavailable', { status: 503 }));
    await expect(writeAutoStopFrozen(frozen, 6)).rejects.toThrow('503');
  });

  it('reads the frozen counter as 0 when the server does not send it', async () => {
    fetchMock.mockResolvedValueOnce(Response.json(enabledBody));
    await refreshEnforcedRiskSettings();
    expect(readEnforcedRiskSnapshot()?.frozenRevision).toBe(0);
    fetchMock.mockResolvedValueOnce(Response.json({ ...enabledBody, enforcedRiskAutoStopFrozenRevision: -1 }));
    await refreshEnforcedRiskSettings();
    expect(readEnforcedRiskSnapshot()?.frozenRevision).toBe(0);
  });

  it('holds openings behind a pushed revision or resync even with no stored read (A11)', async () => {
    fetchMock.mockResolvedValueOnce(new Response('unavailable', { status: 503 }));
    await refreshEnforcedRiskSettings();
    expect(readEnforcedRiskSettings()).toEqual({ status: 'off' });
    let answer: (response: Response) => void = () => {};
    fetchMock.mockImplementationOnce(() => new Promise<Response>((resolve) => (answer = resolve)));
    noteEnforcedRiskRevisionPushed(4);
    // the crate's defaults stand in for closes, which never wait
    expect(readEnforcedRiskSettings()).toEqual({
      status: 'updating',
      settings: { enabled: false },
      plannedStops: {},
      cause: expect.stringMatching(/have not been read yet \(the server answered 503\)/),
    });
    answer(Response.json({ ...enabledBody, revision: 4 }));
    await vi.waitFor(() => expect(readEnforcedRiskSettings().status).toBe('known'));
    __resetEnforcedRiskSettingsForTest();
    rmSync(getStoragePath('enforced-risk.json'), { force: true });
    fetchMock.mockImplementationOnce(() => new Promise<Response>(() => {}));
    noteEnforcedRiskSettingsResync();
    expect(readEnforcedRiskSettings().status).toBe('updating');
  });

  describe.each([
    ['on', { ...enabledBody, revision: 3 }, 'updating'],
    ['off', { ...enabledBody, enforcedRiskMode: { enabled: false }, revision: 3 }, 'known'],
    ['saved as null, so off', { ...enabledBody, enforcedRiskMode: null, revision: 3 }, 'known'],
    ['never read', undefined, 'updating'],
  ])('behind the settings link with the mode %s', (_name, body, status) => {
    const readBefore = async () => {
      if (!body) return;
      fetchMock.mockResolvedValueOnce(Response.json(body));
      await refreshEnforcedRiskSettings();
    };

    it('on a first connect and a reconnect, while the read is out', async () => {
      await readBefore();
      fetchMock.mockImplementation(() => new Promise<Response>(() => {}));
      noteEnforcedRiskSettingsResync();
      expect(readEnforcedRiskSettings().status).toBe(status);
      noteEnforcedRiskSettingsResync();
      expect(readEnforcedRiskSettings().status).toBe(status);
    });

    it('while the settings API is down, naming why where openings wait', async () => {
      const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
      await readBefore();
      fetchMock.mockImplementation(async () => new Response('down', { status: 503 }));
      noteEnforcedRiskRevisionPushed(9);
      await refreshEnforcedRiskSettings();
      const read = readEnforcedRiskSettings();
      expect(read.status).toBe(status);
      if (read.status === 'updating') expect(read.cause).toMatch(/the server answered 503/);
      if (!body) expect(warn).toHaveBeenCalledWith(expect.stringMatching(/not opened until a read succeeds/));
      warn.mockRestore();
    });
  });

  it('PATCHes the exclusions seen flat against the critical base, and reads a moved revision', async () => {
    const sides = [
      ['main', 'BTCUSDT', 'long'],
      ['main', 'ETHUSDT', 'short'],
    ] as const;
    fetchMock.mockResolvedValueOnce(
      Response.json({ ...enabledBody, revision: 7, forgotten: [['main', 'BTCUSDT', 'long'], 'junk'] }),
    );
    await expect(writeAutoStopExcludedForget(sides, 7)).resolves.toEqual({ forgotten: [['main', 'BTCUSDT', 'long']] });
    const [url, init] = fetchMock.mock.calls[0] as [string, RequestInit];
    expect(url).toBe('http://localhost:3000/api/cli/enforced-risk');
    expect(init.method).toBe('PATCH');
    expect((init.headers as Record<string, string>)[CRITICAL_BASE_HEADER]).toBe('7');
    expect((init.headers as Record<string, string>).authorization).toBe('Bearer proxy-token');
    expect(JSON.parse(init.body as string)).toEqual({ enforcedRiskAutoStopExcludedForget: sides });
    // the answer's snapshot lands like any read
    expect(readEnforcedRiskSnapshot()?.revision).toBe(7);
    fetchMock.mockResolvedValueOnce(Response.json({ error: 'critical_settings_moved' }, { status: 409 }));
    await expect(writeAutoStopExcludedForget(sides, 7)).resolves.toBe('moved');
    fetchMock.mockResolvedValueOnce(new Response('too large', { status: 413 }));
    await expect(writeAutoStopExcludedForget(sides, 7)).resolves.toBe('refused');
    fetchMock.mockResolvedValueOnce(new Response('unavailable', { status: 503 }));
    await expect(writeAutoStopExcludedForget(sides, 7)).rejects.toThrow('503');
    vi.mocked(getAuthState).mockReturnValue({ state: 'not_logged_in' } as never);
    await expect(writeAutoStopExcludedForget(sides, 7)).rejects.toThrow('not signed in');
  });

  it('blocks maintenance when the server does not send ownership evidence', async () => {
    fetchMock.mockResolvedValueOnce(
      Response.json({
        ...enabledBody,
        enforcedRiskMode: { ...enabledBody.enforcedRiskMode, autoStopLoss: true },
        enforcedRiskAutoStopOwned: undefined,
        revision: 9,
      }),
    );
    await refreshEnforcedRiskSettings();
    expect(readEnforcedRiskSnapshot()?.settings.autoStopLoss).toBe(true);
    expect(enforcedRiskSettingsCurrent()).toBe(false);
  });

  it('turns Auto SL off with its base and ignores a late read from before the write', async () => {
    const previouslyOn = {
      ...enabledBody,
      enforcedRiskMode: { ...enabledBody.enforcedRiskMode, autoStopLoss: true },
      enforcedRiskAutoStopExcluded: { main: { BTCUSDT: { long: true } } },
      revision: 9,
    };
    fetchMock.mockResolvedValueOnce(Response.json(previouslyOn));
    await refreshEnforcedRiskSettings();
    let answer: (response: Response) => void = () => {};
    fetchMock.mockImplementationOnce(() => new Promise<Response>((resolve) => (answer = resolve)));
    const oldRead = refreshEnforcedRiskSettings();
    fetchMock.mockResolvedValueOnce(Response.json({ ...enabledBody, revision: 10 }));
    await expect(disableAutoStopLoss()).resolves.toEqual({ ok: true });
    const [url, init] = fetchMock.mock.calls[2] as [string, RequestInit];
    expect(url).toBe('http://localhost:3000/api/cli/enforced-risk');
    expect(init.method).toBe('PATCH');
    expect(JSON.parse(String(init.body))).toEqual({ autoStopLoss: false });
    expect((init.headers as Record<string, string>)[CRITICAL_BASE_HEADER]).toBe('9');
    answer(Response.json(previouslyOn));
    await oldRead;
    expect(readEnforcedRiskSnapshot()).toMatchObject({ revision: 10, excluded: {}, owned: { fresh: true } });
    expect(readEnforcedRiskSnapshot()?.settings.autoStopLoss).toBeUndefined();
  });

  it('does not submit a PATCH after the owner changes during its preflight read', async () => {
    let answer: (response: Response) => void = () => {};
    fetchMock.mockImplementationOnce(() => new Promise<Response>((resolve) => (answer = resolve)));
    const pending = runInStorageSession(disableAutoStopLoss);
    selectStorageOwner('user-2');
    vi.mocked(getProxyTokenFromConfig).mockReturnValue('second-token');
    answer(Response.json({ ...enabledBody, revision: 9 }));
    await expect(pending).resolves.toEqual({
      ok: false,
      message: 'Your login changed while Auto SL was being turned off.',
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(readEnforcedRiskSnapshot()).toBeNull();
  });

  it('does not save a PATCH response into a different owner’s cache', async () => {
    fetchMock.mockResolvedValueOnce(Response.json({ ...enabledBody, revision: 9 }));
    await refreshEnforcedRiskSettings();
    let answer: (response: Response) => void = () => {};
    fetchMock.mockImplementationOnce(() => new Promise<Response>((resolve) => (answer = resolve)));
    const pending = runInStorageSession(disableAutoStopLoss);
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));
    selectStorageOwner('user-2');
    answer(Response.json({ ...enabledBody, revision: 10 }));
    await expect(pending).resolves.toEqual({
      ok: false,
      message: 'Your login changed while Auto SL was being turned off.',
    });
    expect(readEnforcedRiskSnapshot()).toBeNull();
  });

  it('directs the user to the app when CLI disable is unavailable', async () => {
    fetchMock.mockResolvedValueOnce(Response.json({ ...enabledBody, revision: 9 }));
    await refreshEnforcedRiskSettings();
    fetchMock.mockResolvedValueOnce(new Response('not found', { status: 404 }));
    const result = await disableAutoStopLoss();
    expect(result.ok).toBe(false);
    expect(!result.ok && result.message).toMatch(/Turn it off in the web or mobile app/);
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

describe('spike rules in the synced settings (TEAL-1316)', () => {
  const rule = (id: string, updatedAt = 1) => ({ id, updatedAt, armed: false });
  const body = (over: Record<string, unknown> = {}) => ({ ...enabledBody, revision: 9, ...over });
  const read = async (over: Record<string, unknown> = {}) => {
    fetchMock.mockResolvedValueOnce(Response.json(body(over)));
    await refreshEnforcedRiskSettings();
  };

  it('tells no rules apart from a server that predates them', async () => {
    await read({ spikeTriggers: null });
    expect(readSpikeSettings()?.spikeTriggers).toEqual({ rules: [] });
    await read();
    expect(readSpikeSettings()?.spikeTriggers).toBeUndefined();
    await expect(saveSpikeTriggers((stored) => stored)).resolves.toMatchObject({ ok: false });
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it('reads locks only while they are on, and the fat finger limit', async () => {
    const lock = { account: 'main', symbol: 'BTCUSDT', side: 'long' };
    await read({ positionLocksEnabled: true, positionLocks: [lock, 'x'], fatFingerProtectionCeiling: 500 });
    expect(readSpikeSettings()).toMatchObject({ positionLocks: [lock], fatFingerCeiling: 500 });
    await read({ positionLocksEnabled: false, positionLocks: [lock] });
    expect(readSpikeSettings()).toMatchObject({ positionLocks: [], fatFingerCeiling: 0 });
  });

  it('keeps the same rules object when a read changed none', async () => {
    await read({ spikeTriggers: { rules: [rule('a')] } });
    const first = readSpikeSettings()?.spikeTriggers;
    await read({ spikeTriggers: { rules: [rule('a')] }, revision: 10 });
    expect(readSpikeSettings()?.spikeTriggers).toBe(first);
  });

  it('saves against the revision it read', async () => {
    await read({ spikeTriggers: { rules: [rule('a')] } });
    const next = { rules: [rule('a'), rule('b')] };
    // the database returns a rule's keys in its own order
    const reordered = next.rules.map(({ id, updatedAt, armed }) => ({ armed, id, updatedAt }));
    fetchMock.mockResolvedValueOnce(Response.json(body({ revision: 10, spikeTriggers: { rules: reordered } })));
    await expect(saveSpikeTriggers(() => next)).resolves.toEqual({ ok: true });
    const [url, init] = fetchMock.mock.calls[1] as [string, RequestInit];
    expect(url).toBe('http://localhost:3000/api/cli/spike-triggers');
    expect((init.headers as Record<string, string>)[CRITICAL_BASE_HEADER]).toBe('9');
    expect(JSON.parse(String(init.body))).toEqual({ spikeTriggers: next });
    expect(readSpikeSettings()).toMatchObject({ revision: 10, spikeTriggers: { rules: reordered } });
  });

  it('sends nothing for a refused change, and says when another device was first', async () => {
    await read({ spikeTriggers: { rules: [] } });
    await expect(saveSpikeTriggers(() => 'No such rule')).resolves.toEqual({ ok: false, message: 'No such rule' });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 409 }));
    fetchMock.mockResolvedValueOnce(Response.json(body({ revision: 11, spikeTriggers: { rules: [rule('z')] } })));
    await expect(saveSpikeTriggers(() => ({ rules: [rule('a')] }))).resolves.toMatchObject({
      ok: false,
      message: expect.stringContaining('another device'),
    });
    expect(readSpikeSettings()?.spikeTriggers).toEqual({ rules: [rule('z')] });
  });

  it('does not report a save the answer does not show', async () => {
    await read({ spikeTriggers: { rules: [rule('a', 1)] } });
    fetchMock.mockResolvedValueOnce(Response.json(body({ revision: 10, spikeTriggers: { rules: [rule('a', 1)] } })));
    fetchMock.mockResolvedValueOnce(Response.json(body({ revision: 10, spikeTriggers: { rules: [rule('a', 1)] } })));
    await expect(saveSpikeTriggers(() => ({ rules: [rule('a', 2)] }))).resolves.toMatchObject({ ok: false });
  });
});

// TEAL-501: an account's BingX bracket links outlive a restart, a tab and a closed browser.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  forgetRestartState,
  restartStateScope,
  restoreRestartState,
  saveRestartState,
} from '../exchanges/rust/restartState';
import { diagnosticConsole } from '../utils/diagnosticRedaction';

const DAY = 24 * 60 * 60 * 1000;
const START = Date.UTC(2026, 11, 26);

const storage = () => {
  const rows = new Map<string, string>();
  return {
    rows,
    get length() {
      return rows.size;
    },
    key: (index: number) => [...rows.keys()][index] ?? null,
    getItem: (key: string) => rows.get(key) ?? null,
    setItem: (key: string, value: string) => void rows.set(key, value),
    removeItem: (key: string) => void rows.delete(key),
  };
};

/** Stands in for the engine: it opens only its own scope, unions brackets and keeps removals. */
const engine = (...own: string[]) => {
  const links = new Set(own);
  const removed = new Set<string>();
  let refusal: string | undefined;
  let dead = false;
  return {
    links,
    close: (link: string) => void removed.add(link),
    die: () => void (dead = true),
    exportRestartState: (scope: string): Uint8Array | undefined => {
      if (dead) return undefined;
      const record = { scope, version: 2, links: [...links].filter((link) => !removed.has(link)).sort() };
      return new TextEncoder().encode(JSON.stringify({ ...record, removed: [...removed].sort() }));
    },
    restoreRestartState: (scope: string, bytes: Uint8Array) => {
      if (dead) return false;
      const record = JSON.parse(new TextDecoder().decode(bytes));
      refusal = record.scope !== scope ? 'account' : record.version > 2 ? 'version' : undefined;
      if (refusal) return false;
      for (const link of record.removed) removed.add(link);
      for (const link of record.links) if (!removed.has(link)) links.add(link);
      return true;
    },
    restartLinks: () => (dead ? undefined : { held: links.size, droppedOpen: 0, ...(refusal ? { refusal } : {}) }),
  };
};

const scope = restartStateScope('bingx', 'api-key-a')!;
const KEY = `tealstreet.restartState\n${scope}`;
const held = (from: { links: Set<string> }) => [...from.links].sort();

describe('restart state', () => {
  let browser: ReturnType<typeof storage>;
  let tab: ReturnType<typeof storage>;
  beforeEach(() => {
    vi.useFakeTimers({ now: START });
    browser = storage();
    tab = storage();
    vi.stubGlobal('localStorage', browser);
    vi.stubGlobal('sessionStorage', tab);
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });
  /** What a new engine on this account starts with. */
  const next = () => {
    const host = engine();
    return { host, restore: restoreRestartState(host, scope) };
  };

  it('is kept only for BingX accounts with a key, scoped by a hash of that key', () => {
    expect(scope).toMatch(/^bingx:[0-9a-f]{64}$/);
    expect(scope).not.toContain('api-key-a');
    expect(restartStateScope('bingx', ' api-key-a ')).toBe(scope);
    expect(restartStateScope('bingx', 'api-key-b')).not.toBe(scope);
    expect(restartStateScope('bingx', 'api-key-a', true)).not.toBe(scope);
    expect(restartStateScope('bybit', 'api-key-a')).toBeUndefined();
    expect(restartStateScope('bingx', '')).toBeUndefined();
    expect(restartStateScope('bingx', undefined)).toBeUndefined();
  });

  it('survives a closed and reopened browser', () => {
    saveRestartState(engine('a'), scope);
    vi.stubGlobal('sessionStorage', storage());
    vi.setSystemTime(START + 3 * DAY);
    const { host, restore } = next();
    expect(restore).toEqual({ outcome: 'restored', restored: 1 });
    expect(held(host)).toEqual(['a']);
  });

  it('does not rewrite an unchanged record, but dates it once a day', () => {
    const host = engine('a');
    const saved = saveRestartState(host, scope);
    const setItem = vi.spyOn(browser, 'setItem');
    expect(saveRestartState(host, scope, saved)).toBe(saved);
    expect(setItem).not.toHaveBeenCalled();
    vi.setSystemTime(START + DAY);
    expect(saveRestartState(host, scope, saved)).not.toBe(saved);
    expect(setItem).toHaveBeenCalledTimes(1);
  });

  it("keeps two tabs' brackets, whichever writes last, and neither rewrites the other", () => {
    const [a, b] = [next().host, next().host];
    a.links.add('a');
    const fromA = saveRestartState(a, scope);
    b.links.add('b');
    const fromB = saveRestartState(b, scope);
    expect(held(next().host)).toEqual(['a', 'b']);
    // The first tab takes in the other's bracket and has nothing to add.
    expect(saveRestartState(a, scope, fromA)).toBe(fromB);
    expect(held(a)).toEqual(['a', 'b']);
    expect(saveRestartState(b, scope, fromB)).toBe(fromB);
  });

  it('keeps a removed bracket removed when an old tab writes later', () => {
    const old = engine('a', 'old');
    const seen = saveRestartState(old, scope);
    const { host } = next();
    host.close('a');
    saveRestartState(host, scope);
    old.links.add('late');
    saveRestartState(old, scope, seen);
    expect(held(next().host)).toEqual(['late', 'old']);
  });

  it('keeps the last record when the engine died, for the one the page builds next', () => {
    const host = engine('a');
    const saved = saveRestartState(host, scope);
    host.die();
    expect(saveRestartState(host, scope, saved)).toBe(saved);
    expect(next().restore.outcome).toBe('restored');
  });

  it("never gives one account's record to another, and drops what an engine refuses", () => {
    const other = restartStateScope('bingx', 'api-key-b')!;
    const otherKey = `tealstreet.restartState\n${other}`;
    saveRestartState(engine('a'), scope);
    expect(restoreRestartState(engine(), other)).toEqual({ outcome: 'none', restored: 0 });
    browser.setItem(otherKey, browser.getItem(KEY)!);
    const refusing = engine();
    expect(restoreRestartState(refusing, other)).toEqual({ outcome: 'refused', restored: 0, refusal: 'account' });
    expect(held(refusing)).toEqual([]);
    expect(browser.getItem(otherKey)).toBeNull();
    expect(browser.getItem(KEY)).not.toBeNull();
    browser.setItem(otherKey, `${START}\n%%not base64`);
    expect(restoreRestartState(engine(), other)).toEqual({ outcome: 'refused', restored: 0, refusal: 'malformed' });
    expect(browser.getItem(otherKey)).toBeNull();
  });

  it.each([
    ['not base64', `${START}\n%%`],
    ['not a stored value', 'garbage'],
    ['another account', `${START}\n${btoa(JSON.stringify({ scope: 'other', version: 2, links: ['x'], removed: [] }))}`],
  ])('starts a fresh record when the stored one is unreadable (%s), and says so once', (_, unreadable) => {
    const warn = vi.spyOn(diagnosticConsole, 'warn').mockImplementation(() => {});
    const host = engine('a');
    let seen = saveRestartState(host, scope);
    browser.setItem(KEY, unreadable);
    for (let frame = 0; frame < 3; frame += 1) seen = saveRestartState(host, scope, seen);
    expect(warn).toHaveBeenCalledTimes(1);
    expect(warn.mock.calls[0][0]).toMatch(/unreadable \((malformed|account)\); starting a fresh one/);
    expect(held(next().host)).toEqual(['a']);

    // The same as an engine starts.
    browser.setItem(KEY, unreadable);
    expect(next().restore).toMatchObject({ outcome: 'refused', restored: 0 });
    expect(warn).toHaveBeenCalledTimes(2);
    expect(browser.getItem(KEY)).toBeNull();
  });

  it('says once that a record is unreadable even while the fresh one cannot be stored', () => {
    const warn = vi.spyOn(diagnosticConsole, 'warn').mockImplementation(() => {});
    browser.setItem(KEY, 'garbage');
    vi.spyOn(browser, 'setItem').mockImplementation(() => {
      throw new Error('quota exceeded');
    });
    for (let frame = 0; frame < 3; frame += 1)
      expect(() => saveRestartState(engine('a'), scope)).toThrow('quota exceeded');
    expect(warn).toHaveBeenCalledTimes(1);
  });

  it("leaves a newer build's record alone", () => {
    const record = JSON.stringify({ scope, version: 3, links: ['a'], removed: [] });
    const newer = `${START}\n${btoa(record)}`;
    browser.setItem(KEY, newer);
    const { host, restore } = next();
    expect(restore).toEqual({ outcome: 'refused', restored: 0, refusal: 'version' });
    host.links.add('b');
    saveRestartState(host, scope);
    expect(browser.getItem(KEY)).toBe(newer);
  });

  it("moves a tab's own earlier record over once", () => {
    const earlier = btoa(String.fromCharCode(...engine('tab').exportRestartState(scope)!));
    tab.setItem(KEY, earlier);
    saveRestartState(engine('shared'), scope);
    expect(next().restore).toEqual({ outcome: 'restored', restored: 2 });
    expect(tab.rows.size).toBe(0);
    expect(held(next().host)).toEqual(['shared', 'tab']);

    // Not moved, not lost.
    tab.setItem(KEY, btoa(String.fromCharCode(...engine('kept').exportRestartState(scope)!)));
    vi.spyOn(browser, 'setItem').mockImplementation(() => {
      throw new Error('quota exceeded');
    });
    next();
    expect(tab.rows.size).toBe(1);
  });

  it('removes the record with its account, and no running tab writes it back', () => {
    const running = next().host;
    running.links.add('a');
    const seen = saveRestartState(running, scope);
    tab.setItem(KEY, btoa('earlier'));
    vi.setSystemTime(START + 1000);
    forgetRestartState('bingx', 'api-key-a');
    expect(tab.rows.size).toBe(0);
    running.links.add('b');
    saveRestartState(running, scope, seen);
    expect(browser.getItem(KEY)).toBe(`${START + 1000}\n`);
    // Added again, it starts with nothing and is kept again.
    vi.setSystemTime(START + 2000);
    const { host, restore } = next();
    expect(restore).toEqual({ outcome: 'none', restored: 0 });
    host.links.add('c');
    saveRestartState(host, scope);
    expect(held(next().host)).toEqual(['c']);
  });

  it('drops only records unused for 30 days', () => {
    const other = restartStateScope('bingx', 'api-key-b')!;
    saveRestartState(engine('a'), scope);
    browser.setItem('unrelated', 'kept');
    vi.setSystemTime(START + 30 * DAY);
    restoreRestartState(engine(), other);
    expect(browser.getItem(KEY)).not.toBeNull();
    vi.setSystemTime(START + 30 * DAY + 1);
    restoreRestartState(engine(), other);
    expect(browser.getItem(KEY)).toBeNull();
    expect(browser.getItem('unrelated')).toBe('kept');
  });

  it("leaves the other tabs' record when storage is full", () => {
    const saved = saveRestartState(engine('a'), scope);
    vi.spyOn(browser, 'setItem').mockImplementation(() => {
      throw new Error('quota exceeded');
    });
    expect(() => saveRestartState(engine('b'), scope)).toThrow('quota exceeded');
    expect(browser.getItem(KEY)).toBe(saved);
  });

  it('does nothing without storage, or with an engine that cannot share its record', () => {
    const alone = { ...engine('a'), restartLinks: () => ({ held: 1 }) };
    tab.setItem(KEY, 'earlier');
    expect(saveRestartState(alone, scope)).toBeUndefined();
    expect(restoreRestartState(alone, scope)).toEqual({ outcome: 'unavailable', restored: 0 });
    expect(tab.rows.size).toBe(1);
    vi.stubGlobal('localStorage', undefined);
    expect(saveRestartState(engine(), scope)).toBeUndefined();
    expect(next().restore).toEqual({ outcome: 'unavailable', restored: 0 });
  });
});

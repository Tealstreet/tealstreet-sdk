// TEAL-501: a page engine's BingX bracket links outlive its restart in this tab.
import { afterEach, describe, expect, it, vi } from 'vitest';

import {
  releaseRestartState,
  restartStateScope,
  restoreRestartState,
  saveRestartState,
} from '../exchanges/rust/restartState';

const storage = () => {
  const rows = new Map<string, string>();
  return {
    rows,
    getItem: (key: string) => rows.get(key) ?? null,
    setItem: (key: string, value: string) => void rows.set(key, value),
    removeItem: (key: string) => void rows.delete(key),
  };
};

/** Stands in for the engine: it opens only records sealed for its own scope. */
const engine = (state: Uint8Array | null = new Uint8Array([1, 2, 250])) => {
  const restored: Array<[string, Uint8Array]> = [];
  return {
    restored,
    exportRestartState: (scope: string) =>
      state ? Uint8Array.from([...new TextEncoder().encode(scope), ...state]) : undefined,
    restoreRestartState: (scope: string, record: Uint8Array) => {
      const prefix = new TextEncoder().encode(scope);
      if (!prefix.every((byte, index) => record[index] === byte)) return false;
      restored.push([scope, record]);
      return true;
    },
  };
};

describe('restart state', () => {
  afterEach(() => vi.unstubAllGlobals());

  it('is kept only for BingX accounts with a key, scoped by a hash of that key', () => {
    const scope = restartStateScope('bingx', 'api-key-a');
    expect(scope).toMatch(/^bingx:[0-9a-f]{64}$/);
    expect(scope).not.toContain('api-key-a');
    expect(restartStateScope('bingx', ' api-key-a ')).toBe(scope);
    expect(restartStateScope('bingx', 'api-key-b')).not.toBe(scope);
    expect(restartStateScope('bingx', 'api-key-a', true)).not.toBe(scope);
    expect(restartStateScope('bybit', 'api-key-a')).toBeUndefined();
    expect(restartStateScope('bingx', '')).toBeUndefined();
    expect(restartStateScope('bingx', undefined)).toBeUndefined();
  });

  it('gives the next engine for the same account what the last one kept', () => {
    const tab = storage();
    vi.stubGlobal('sessionStorage', tab);
    const scope = restartStateScope('bingx', 'api-key-a')!;
    const saved = saveRestartState(engine(), scope);
    expect(saved).toBeDefined();
    // Unchanged state is not rewritten.
    const setItem = vi.spyOn(tab, 'setItem');
    expect(saveRestartState(engine(), scope, saved)).toBe(saved);
    expect(setItem).not.toHaveBeenCalled();
    const next = engine();
    // An engine build without counts or reasons.
    expect(restoreRestartState(next, scope)).toEqual({ outcome: 'restored', restored: 0 });
    expect(next.restored).toHaveLength(1);
    expect([...next.restored[0][1].slice(-3)]).toEqual([1, 2, 250]);
  });

  it("never gives one account's record to another, and drops what an engine refuses", () => {
    const tab = storage();
    vi.stubGlobal('sessionStorage', tab);
    const a = restartStateScope('bingx', 'api-key-a')!;
    const b = restartStateScope('bingx', 'api-key-b')!;
    saveRestartState(engine(), a);
    const other = engine();
    expect(restoreRestartState(other, b)).toEqual({ outcome: 'none', restored: 0 });
    expect(other.restored).toHaveLength(0);
    // A record stored under this scope that the engine refuses is removed.
    tab.setItem(`tealstreet.restartState\n${b}`, tab.getItem(`tealstreet.restartState\n${a}`)!);
    expect(restoreRestartState({ ...other, restartLinks: () => ({ held: 0, refusal: 'account' }) }, b)).toEqual({
      outcome: 'refused',
      restored: 0,
      refusal: 'account',
    });
    expect(tab.getItem(`tealstreet.restartState\n${b}`)).toBeNull();
    expect(tab.getItem(`tealstreet.restartState\n${a}`)).not.toBeNull();
    tab.setItem(`tealstreet.restartState\n${b}`, '%%not base64');
    expect(restoreRestartState(other, b)).toEqual({ outcome: 'refused', restored: 0, refusal: 'malformed' });
    expect(tab.getItem(`tealstreet.restartState\n${b}`)).toBeNull();
  });

  it('keeps the last record when the engine died, for the one the page builds next', () => {
    const tab = storage();
    vi.stubGlobal('sessionStorage', tab);
    const scope = restartStateScope('bingx', 'api-key-a')!;
    const saved = saveRestartState(engine(), scope);
    expect(saveRestartState(engine(null), scope, saved)).toBe(saved);
    const failing = {
      ...engine(),
      exportRestartState: () => {
        throw new Error('engine failed');
      },
    };
    expect(() => saveRestartState(failing, scope, saved)).toThrow('engine failed');
    expect(restoreRestartState(engine(), scope).outcome).toBe('restored');
  });

  /** Holds named links and merges a record into them, as the engine does. */
  const linkEngine = (...own: string[]) => {
    const links = new Set(own);
    return {
      links,
      exportRestartState: (): Uint8Array | undefined => new TextEncoder().encode([...links].sort().join()),
      restoreRestartState: (_scope: string, record: Uint8Array) => {
        for (const link of new TextDecoder().decode(record).split(',')) links.add(link);
        return true;
      },
      restartLinks: () => ({ held: links.size }),
    };
  };

  it("never lets an older engine that ends late drop the newer one's links", () => {
    vi.stubGlobal('sessionStorage', storage());
    const scope = restartStateScope('bingx', 'api-key-overlap')!;
    const older = linkEngine();
    restoreRestartState(older, scope);
    older.links.add('a');
    const olderSaved = saveRestartState(older, scope);
    const newer = linkEngine();
    expect(restoreRestartState(newer, scope)).toEqual({ outcome: 'restored', restored: 1 });
    newer.links.add('b');
    const newerSaved = saveRestartState(newer, scope);
    // The older engine finishes its stops after the newer one placed a bracket.
    older.links.add('c');
    saveRestartState(older, scope, olderSaved);
    releaseRestartState(older, scope);
    saveRestartState(newer, scope, newerSaved);
    const next = linkEngine();
    restoreRestartState(next, scope);
    expect([...next.links].sort()).toEqual(['a', 'b', 'c']);
  });

  it('keeps both when the newer engine ends first', () => {
    vi.stubGlobal('sessionStorage', storage());
    const scope = restartStateScope('bingx', 'api-key-overlap')!;
    const older = linkEngine('a');
    restoreRestartState(older, scope);
    const newer = linkEngine('b');
    restoreRestartState(newer, scope);
    saveRestartState(newer, scope);
    releaseRestartState(newer, scope);
    saveRestartState(older, scope);
    const next = linkEngine();
    restoreRestartState(next, scope);
    expect([...next.links].sort()).toEqual(['a', 'b']);
  });

  it('removes the older record when a newer one cannot be written', () => {
    const tab = storage();
    vi.stubGlobal('sessionStorage', tab);
    const scope = restartStateScope('bingx', 'api-key-a')!;
    const saved = saveRestartState(engine(), scope);
    vi.spyOn(tab, 'setItem').mockImplementation(() => {
      throw new Error('quota exceeded');
    });
    expect(() => saveRestartState(engine(new Uint8Array([9])), scope, saved)).toThrow('quota exceeded');
    expect(tab.rows.size).toBe(0);
  });

  it('does nothing without storage, as in a worker or the CLI', () => {
    vi.stubGlobal('sessionStorage', undefined);
    const scope = restartStateScope('bingx', 'api-key-a')!;
    expect(saveRestartState(engine(), scope)).toBeUndefined();
    expect(restoreRestartState(engine(), scope)).toEqual({ outcome: 'unavailable', restored: 0 });
  });
});

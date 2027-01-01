import { vi } from 'vitest';

type Request = (name: string, ...rest: any[]) => Promise<unknown>;

/** This browser's localStorage and Web Locks. `endPages` lets go of every lock, as a page load does. */
export const stubTabStorage = () => {
  const rows = new Map<string, string>();
  const held = new Map<string, unknown>();
  const state = { full: false };
  const request: Request = async (name, ...rest) => {
    const callback = rest.pop();
    await Promise.resolve();
    if (held.has(name)) return rest[0]?.ifAvailable ? callback(null) : new Promise(() => {});
    const lock = { name };
    held.set(name, lock);
    try {
      return await callback(lock);
    } finally {
      if (held.get(name) === lock) held.delete(name);
    }
  };
  const locks = { request };
  vi.stubGlobal('navigator', { locks });
  vi.stubGlobal('localStorage', {
    get length() {
      return rows.size;
    },
    key: (index: number) => [...rows.keys()][index] ?? null,
    getItem: (key: string) => rows.get(key) ?? null,
    setItem: (key: string, value: string) => {
      if (state.full) throw new Error('storage is full');
      rows.set(key, value);
    },
    removeItem: (key: string) => void rows.delete(key),
  });
  return { rows, held, locks, state, endPages: () => held.clear() };
};

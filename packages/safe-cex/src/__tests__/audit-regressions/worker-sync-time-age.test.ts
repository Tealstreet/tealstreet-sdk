import { afterEach, beforeEach, expect, it, vi } from 'vitest';

// The real worker entry with account construction stubbed: only `sync-time` is exercised.
vi.mock('../../webworker/ExchangeWorker', () => ({ ExchangeWorker: class {} }));
vi.mock('../../webworker/TelgramWorker', () => ({ TelegramWorker: class {} }));
const syncFromServerTime = vi.hoisted(() => vi.fn());
const hasTimeSync = vi.hoisted(() => vi.fn(() => true));
vi.mock('../../utils/virtualClock', () => ({ virtualClock: { syncFromServerTime, hasTimeSync } }));

const SENT = 1_765_600_000_000;

beforeEach(() => {
  vi.resetModules();
  syncFromServerTime.mockClear();
  hasTimeSync.mockImplementation(() => true);
  vi.useFakeTimers({ toFake: ['Date'] });
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

async function loadWorker() {
  const listeners = new Map<string, (event: any) => unknown>();
  vi.stubGlobal('self', {
    addEventListener: (type: string, listener: (event: any) => unknown) => listeners.set(type, listener),
    postMessage: vi.fn(),
  });
  await import('../../webworker/store.webworker');
  return (data: unknown) => listeners.get('message')!({ data: { op: 'sync-time', data } });
}

it('ages a sync-time push by the time it spent queued (TEALSTREET-NEXT-F7T)', async () => {
  const push = await loadWorker();
  vi.setSystemTime(SENT + 12_162);
  await push({ timeMs: SENT - 3_000, sentAtMs: SENT });
  expect(syncFromServerTime).toHaveBeenCalledWith(SENT - 3_000 + 12_162);
});

it('applies an unstamped push unaged and drops one past the age cap', async () => {
  const push = await loadWorker();
  vi.setSystemTime(SENT + 120_000);
  await push({ timeMs: SENT });
  expect(syncFromServerTime).toHaveBeenCalledWith(SENT);
  syncFromServerTime.mockClear();
  await push({ timeMs: SENT, sentAtMs: SENT });
  expect(syncFromServerTime).not.toHaveBeenCalled();
});

it('applies a late first push aged while the worker has no clock', async () => {
  const push = await loadWorker();
  hasTimeSync.mockImplementation(() => false);
  vi.setSystemTime(SENT + 75_000);
  await push({ timeMs: SENT - 3_000, sentAtMs: SENT });
  expect(syncFromServerTime).toHaveBeenCalledWith(SENT - 3_000 + 75_000);
});

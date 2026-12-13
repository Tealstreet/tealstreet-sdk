// @vitest-environment node
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

// A browser worker: no `window`, and not a Node server, so clock startup waits on the page's push.
vi.mock('../../utils/runtime', () => ({ isNodeOrBunRuntime: () => false }));
vi.mock('../../webworker/ExchangeWorker', () => ({ ExchangeWorker: class {} }));
vi.mock('../../webworker/TelgramWorker', () => ({ TelegramWorker: class {} }));

const SENT = 1_765_600_000_000;
const pageWindow = (globalThis as { window?: unknown }).window;

beforeEach(() => {
  vi.resetModules();
  // The package test setup defines a fixed `window`; a worker has none, so startup waits on the push.
  (globalThis as { window?: unknown }).window = undefined;
  vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
});
afterEach(() => {
  (globalThis as { window?: unknown }).window = pageWindow;
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it('starts on a first sync-time push that sat queued past the age cap (F7T)', async () => {
  const listeners = new Map<string, (event: any) => unknown>();
  vi.stubGlobal('self', {
    addEventListener: (type: string, listener: (event: any) => unknown) => listeners.set(type, listener),
    postMessage: vi.fn(),
  });
  await import('../../webworker/store.webworker');
  const { virtualClock } = await import('../../utils/virtualClock');
  const push = (data: unknown) => listeners.get('message')!({ data: { op: 'sync-time', data } });

  // The page posted at SENT, then froze for 75 s before the worker read it.
  vi.setSystemTime(SENT + 75_000);
  const started = virtualClock.start().then(
    () => 'started',
    (error: Error) => error.message,
  );
  // Let startup reach its wait for the host's clock before the push lands.
  await vi.advanceTimersByTimeAsync(0);
  await push({ timeMs: SENT - 3_000, sentAtMs: SENT });
  await vi.advanceTimersByTimeAsync(30_000);
  await expect(started).resolves.toBe('started');
  expect(virtualClock.getCurrentTimeMs()).toBe(Date.now() - 3_000);

  // Once it has a clock, a later push that stale is dropped and the offset stands.
  await push({ timeMs: SENT + 50_000, sentAtMs: SENT });
  expect(virtualClock.getCurrentTimeMs()).toBe(Date.now() - 3_000);
  virtualClock.stop();
});

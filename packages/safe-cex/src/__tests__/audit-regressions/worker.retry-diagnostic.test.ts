import { afterEach, expect, it, vi } from 'vitest';

import { OrderStopTriggerType } from '../../types';

vi.mock('../../utils/virtualClock', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../utils/virtualClock')>();
  return { ...actual, virtualClock: { ...actual.virtualClock, start: vi.fn(async () => undefined) } };
});
const { RustEngineExchange } = await import('../../exchanges/rust/rust.exchange');
const fixture = vi.hoisted(() => ({ message: '', fields: {} as Record<string, string> }));
class WaitingRust extends RustEngineExchange {
  override start = async () => {
    // Real native-event ingress: this updates lastReadFailure before startup times out.
    (this as any).receiveEvent({
      code: 'request.failed',
      level: 'debug',
      message: fixture.message,
      fields: fixture.fields,
    });
    await new Promise<void>(() => {});
  };
}
vi.mock('../../exchanges/registry', () => ({
  exchangeRegistry: {
    get bybit() {
      return async () => WaitingRust;
    },
  },
}));
const { ExchangeWorker } = await import('../../webworker/ExchangeWorker');
const retryWorker = (postMessage: ReturnType<typeof vi.fn>) =>
  new ExchangeWorker(
    { postMessage } as unknown as Worker,
    'fixture-account',
    'bybit',
    { key: '', secret: '' },
    { placeOrder: { tpTriggerType: OrderStopTriggerType.MarkPrice, slTriggerType: OrderStopTriggerType.MarkPrice } },
    {
      supportedTPSLTriggerTypes: [],
      privateProxyIps: [],
      defaultTPTriggerType: undefined,
      defaultSLTriggerType: undefined,
    },
    'synthetic-session',
  );
const material = 'synthetic-retry-diagnostic-material';
afterEach(() => {
  vi.clearAllTimers();
  vi.useRealTimers();
});

it.each([`gateway failed jwt="${material}"`, 'gateway busy (request-17)'])(
  'keeps retry warnings diagnostic-only after a real startup timeout: %s',
  async (message) => {
    vi.useFakeTimers();
    fixture.message = message;
    fixture.fields = {};
    const postMessage = vi.fn();
    const worker = retryWorker(postMessage);
    try {
      const pending = worker.start();
      await vi.advanceTimersByTimeAsync(120_000);
      expect(await pending).toBe(false);
      expect(worker.retryTimedOutStart()).toBe(true);
      const warnings = postMessage.mock.calls.map(([packet]) => packet).filter((packet) => packet.op === 'warning');
      expect(warnings).toHaveLength(1);
      expect(JSON.stringify(warnings)).not.toContain(material);
      expect(warnings[0].data[0]).toContain('retrying in 10s.');
      expect(warnings[0].data[1]).toEqual({ forceToast: true, code: 'start.retrying' });
      expect((worker as unknown as { _startAnswer?: string })._startAnswer).not.toContain(material);
      if (!message.includes(material)) expect(warnings[0].data[0]).toContain(message);
      expect(fixture.message).toBe(message);
      // The logged start error carries the reason too.
      const packets = JSON.stringify(postMessage.mock.calls);
      expect(packets).toContain('Exchange start timed out after');
      expect(packets).not.toContain(material);
    } finally {
      worker.dispose();
    }
  },
);

it('calls reads that ran out of time a slow connection, not a venue answer', async () => {
  vi.useFakeTimers();
  fixture.message = 'Startup read failed; retry scheduled';
  fixture.fields = { kind: 'timeout' };
  const postMessage = vi.fn();
  const worker = retryWorker(postMessage);
  try {
    const pending = worker.start();
    await vi.advanceTimersByTimeAsync(120_000);
    expect(await pending).toBe(false);
    expect(worker.retryTimedOutStart()).toBe(true);
    const warning = postMessage.mock.calls.map(([packet]) => packet).find((packet) => packet.op === 'warning');
    expect(warning.data).toEqual([
      'bybit is still loading on a slow connection; retrying in 10s.',
      { forceToast: true, code: 'start.retrying' },
    ]);
  } finally {
    worker.dispose();
  }
});

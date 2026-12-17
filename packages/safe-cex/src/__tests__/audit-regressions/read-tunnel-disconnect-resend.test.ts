import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { EngineHost } from '@tealstreet/safe-cex-wasm/host';
import { RustEngineExchange, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { setTelemetrySink } from '../../telemetry';
import { engineCapabilities } from '../fixtures/engineCapabilities';

// TEAL-820 (Sentry TEALSTREET-NEXT-EVS): one tunnel socket close after a wake failed every candle
// read in flight on it, and the host sink counts three of one read in two minutes as a persistent
// outage. A listed read lost to `disconnect` was never answered, so it is sent once more.
const DISCONNECT = 'HTTP transport request failed (cause: disconnect)';
const exchanges: { dispose(): void }[] = [];
type Capture = (error: unknown, context: { tags?: Record<string, unknown> }) => void;
let captureException: ReturnType<typeof vi.fn<Capture>>;

beforeEach(() => {
  for (const method of ['error', 'warn', 'trace'] as const) vi.spyOn(console, method).mockImplementation(() => {});
  captureException = vi.fn<Capture>();
  setTelemetrySink({ captureException });
});
afterEach(() => {
  for (const value of exchanges.splice(0)) value.dispose();
  setTelemetrySink({});
  vi.restoreAllMocks();
});

/** A page engine whose `failures` first sends of each op fail with `message`, then answer. */
const pageEngine = (failures: number, message = DISCONNECT) => {
  const sends: string[] = [];
  const engine = {
    command: (json: string) => {
      const { command, op } = JSON.parse(json);
      sends.push(op);
      const failed = sends.filter((sent) => sent === op).length <= failures;
      return JSON.stringify([
        failed ? { op: 'done', command, error: message, detail: { message } } : { op: 'done', command, result: '[]' },
      ]);
    },
  };
  const host = new EngineHost(
    engine as never,
    { now: () => 0, setTimeout: () => 0, clearTimeout: () => {} } as never,
    {},
    { commandTimeoutMs: 1_000 },
  );
  setWasmEngineLoader(() => new Promise(() => {}));
  const value = new RustEngineExchange('binance', { key: '', secret: '', publicDataOnly: true }, new FrameStore());
  exchanges.push(value);
  Object.assign(value as unknown as Record<string, unknown>, {
    capabilityRecord: JSON.parse(engineCapabilities('binance')),
    host: { command: (command: unknown) => host.command(command as never), dispose: () => {}, flush: () => {} },
  });
  return { exchange: value as unknown as { command: (command: { op: string }) => Promise<unknown> }, sends };
};

describe('a read lost to a tunnel disconnect', () => {
  it('resends each concurrent candle read once and reports nothing when the resend answers', async () => {
    const { exchange, sends } = pageEngine(3);
    const reads = [1, 2, 3].map(() => exchange.command({ op: 'fetchCandles' }));
    await expect(Promise.all(reads)).resolves.toEqual([[], [], []]);
    expect(sends.filter((op) => op === 'fetchCandles')).toHaveLength(6);
    expect(captureException).not.toHaveBeenCalled();
  });

  it('reports a read whose resend is also lost, once, still tagged transient', async () => {
    const { exchange, sends } = pageEngine(2);
    await expect(exchange.command({ op: 'fetchCandles' })).rejects.toMatchObject({ message: DISCONNECT });
    expect(sends).toEqual(['fetchCandles', 'fetchCandles']);
    expect(captureException).toHaveBeenCalledOnce();
    expect(captureException.mock.calls[0][1].tags).toMatchObject({ transient_read_op: 'fetchCandles' });
  });

  it.each([
    ['an answered failure', 'HTTP transport request failed (cause: response-decode)'],
    ['a tunnel-reported error', 'HTTP transport request failed (cause: tunnel)'],
    ['a direct fetch failure', 'HTTP transport request failed (cause: direct-fetch)'],
    ['a timeout', 'Request timed out'],
  ])('sends %s once and reports it', async (_name, message) => {
    const { exchange, sends } = pageEngine(1, message);
    await expect(exchange.command({ op: 'fetchCandles' })).rejects.toMatchObject({ message });
    expect(sends).toEqual(['fetchCandles']);
    expect(captureException).toHaveBeenCalledOnce();
  });

  it.each(['placeOrders', 'cancelOrders', 'fetchOrderBook'])('never resends %s', async (op) => {
    const { exchange, sends } = pageEngine(1);
    await expect(exchange.command({ op })).rejects.toMatchObject({ message: DISCONNECT });
    expect(sends).toEqual([op]);
    expect(captureException).toHaveBeenCalledOnce();
  });

  it('does not resend after the exchange is disposed', async () => {
    const { exchange, sends } = pageEngine(1);
    const read = exchange.command({ op: 'fetchCandles' });
    exchanges[0].dispose();
    await expect(read).rejects.toBeDefined();
    expect(sends).toEqual(['fetchCandles']);
  });
});

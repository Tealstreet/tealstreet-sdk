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
const pageEngine = (
  failures: number,
  message = DISCONNECT,
  {
    detail = {},
    elapseMs = 0,
    engineElapseMs = 0,
    wallStepMs = 0,
    resendHangs = false,
    publicDataOnly = true,
    onSend,
  }: {
    detail?: Record<string, unknown>;
    elapseMs?: number;
    engineElapseMs?: number;
    wallStepMs?: number;
    resendHangs?: boolean;
    publicDataOnly?: boolean;
    onSend?: (exchange: RustEngineExchange) => void;
  } = {},
) => {
  const sends: string[] = [];
  const waits: number[] = [];
  let now = 1_000_000;
  let wall = 2_000_000_000_000;
  let engineNow = 5_000_000;
  const timers: (() => void)[] = [];
  vi.spyOn(performance, 'now').mockImplementation(() => now);
  vi.spyOn(Date, 'now').mockImplementation(() => wall);
  const engine = {
    command: (json: string) => {
      const { command, op, timeoutMs } = JSON.parse(json);
      sends.push(op);
      waits.push(timeoutMs);
      now += elapseMs;
      wall += wallStepMs;
      engineNow += engineElapseMs;
      onSend?.(value);
      const failed = sends.filter((sent) => sent === op).length <= failures;
      if (!failed && resendHangs) return '[]';
      return JSON.stringify([
        failed
          ? { op: 'done', command, error: message, detail: { message, ...detail } }
          : { op: 'done', command, result: '[]' },
      ]);
    },
  };
  const host = new EngineHost(
    engine as never,
    {
      now: () => 0,
      setTimeout: (callback: () => void) => timers.push(callback),
      clearTimeout: () => {},
    } as never,
    {},
    { commandTimeoutMs: 5_000 },
  );
  setWasmEngineLoader(() => new Promise(() => {}));
  const value = new RustEngineExchange(
    'binance',
    { key: '', secret: '', publicDataOnly, extra: { rustCommandTimeoutMs: 5_000 } },
    new FrameStore(),
  );
  exchanges.push(value);
  Object.assign(value as unknown as Record<string, unknown>, {
    capabilityRecord: JSON.parse(engineCapabilities('binance')),
    engineNow: () => engineNow,
    host: {
      command: (command: unknown, options?: unknown) => host.command(command as never, options as never),
      dispose: () => {},
      flush: () => {},
    },
  });
  return {
    // The page candle source states its own deadline; a worker-served read does not.
    exchange: {
      command: (command: Record<string, unknown>, options: { timeoutMs?: number } = { timeoutMs: 5_000 }) =>
        (
          value as unknown as {
            command: (command: Record<string, unknown>, options: { timeoutMs?: number }) => Promise<unknown>;
          }
        ).command(command, options),
    },
    sends,
    waits,
    expireTimers: () => timers.splice(0).forEach((fire) => fire()),
  };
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

  it("gives the resend only what is left of the caller's wait", async () => {
    const { exchange, waits } = pageEngine(1, DISCONNECT, { elapseMs: 2_000 });
    await expect(exchange.command({ op: 'fetchCandles' })).resolves.toEqual([]);
    expect(waits).toEqual([5_000, 3_000]);
  });

  it('does not resend a read lost too close to its deadline', async () => {
    const { exchange, sends } = pageEngine(1, DISCONNECT, { elapseMs: 4_500 });
    await expect(exchange.command({ op: 'fetchCandles' })).rejects.toMatchObject({ message: DISCONNECT });
    expect(sends).toEqual(['fetchCandles']);
    expect(captureException).toHaveBeenCalledOnce();
  });

  it.each([
    ['a typed timeout', { kind: 'timeout', outcome: 'notSent' }],
    ['a venue answer', { kind: 'network', venueCode: '-1001' }],
  ])('never resends %s carrying the disconnect text', async (_name, detail) => {
    const { exchange, sends } = pageEngine(1, DISCONNECT, { detail });
    await expect(exchange.command({ op: 'fetchCandles' })).rejects.toMatchObject({ message: DISCONNECT });
    expect(sends).toEqual(['fetchCandles']);
  });

  it('does not resend a read that would serialize as another op', async () => {
    const { exchange, sends } = pageEngine(1);
    let serialized = 0;
    const command = {
      op: 'fetchCandles',
      toJSON(this: Record<string, unknown>) {
        const { toJSON: _toJSON, ...fields } = this;
        serialized += 1;
        return { ...fields, op: serialized === 1 ? 'fetchCandles' : 'placeOrders' };
      },
    };
    await expect(exchange.command(command)).rejects.toMatchObject({ message: DISCONNECT });
    expect(sends).toEqual(['fetchCandles']);
  });

  it('measures the remaining wait on the monotonic clock, not the wall clock', async () => {
    const { exchange, waits } = pageEngine(1, DISCONNECT, { elapseMs: 2_000, wallStepMs: -60_000 });
    await expect(exchange.command({ op: 'fetchCandles' })).resolves.toEqual([]);
    expect(waits).toEqual([5_000, 3_000]);
  });

  it('reports the original disconnect, tagged, when the shortened resend times out', async () => {
    const { exchange, sends, expireTimers } = pageEngine(1, DISCONNECT, { elapseMs: 2_000, resendHangs: true });
    const read = exchange.command({ op: 'fetchCandles' });
    await vi.waitFor(() => expect(sends).toHaveLength(2));
    expireTimers();
    await expect(read).rejects.toMatchObject({ message: DISCONNECT, kind: 'network' });
    expect(captureException).toHaveBeenCalledOnce();
    expect(captureException.mock.calls[0][1].tags).toMatchObject({ transient_read_op: 'fetchCandles' });
  });

  it('floors a fractional remaining wait for the host', async () => {
    const { exchange, waits } = pageEngine(1, DISCONNECT, { elapseMs: 2_000.25 });
    await expect(exchange.command({ op: 'fetchCandles' })).resolves.toEqual([]);
    expect(waits).toEqual([5_000, 2_999]);
    expect(captureException).not.toHaveBeenCalled();
  });

  it('does not resend when a serializer rewrites the admitted op on its receiver', async () => {
    const { exchange, sends } = pageEngine(1, DISCONNECT, { publicDataOnly: false });
    let serialized = 0;
    const command: Record<string, unknown> = {
      op: 'fetchFills',
      symbol: 'BTCUSDT',
      toJSON(this: Record<string, unknown>) {
        serialized += 1;
        if (serialized === 2) this.op = 'cancelSymbolOrders';
        const { toJSON: _toJSON, ...fields } = this;
        return fields;
      },
    };
    await expect(exchange.command(command)).rejects.toMatchObject({ message: DISCONNECT });
    expect(sends).toEqual(['fetchFills']);
    expect(captureException.mock.calls[0][1].tags).toMatchObject({ transient_read_op: 'fetchFills' });
  });

  it('refuses the resend of a private history read once the account is on public data', async () => {
    const { exchange, sends } = pageEngine(1, DISCONNECT, {
      publicDataOnly: false,
      onSend: (current) => {
        (current.options as { publicDataOnly?: boolean }).publicDataOnly = true;
      },
    });
    await expect(exchange.command({ op: 'fetchFills', symbol: 'BTCUSDT' })).rejects.toMatchObject({
      kind: 'unsupported',
      outcome: 'notSent',
    });
    expect(sends).toEqual(['fetchFills']);
    expect(captureException).not.toHaveBeenCalled();
  });

  it('does not resend a read whose caller states no deadline of its own', async () => {
    const { exchange, sends } = pageEngine(1);
    await expect(exchange.command({ op: 'fetchCandles' }, {})).rejects.toMatchObject({ message: DISCONNECT });
    expect(sends).toEqual(['fetchCandles']);
    expect(captureException).toHaveBeenCalledOnce();
  });

  it("measures elapsed time on the host's own clock too", async () => {
    const { exchange, sends } = pageEngine(1, DISCONNECT, { engineElapseMs: 4_500 });
    await expect(exchange.command({ op: 'fetchCandles' })).rejects.toMatchObject({ message: DISCONNECT });
    expect(sends).toEqual(['fetchCandles']);
    expect(captureException).toHaveBeenCalledOnce();
  });
});

describe('a rejection whose fields cannot be read', () => {
  it('reaches the caller unchanged', async () => {
    setWasmEngineLoader(() => new Promise(() => {}));
    const value = new RustEngineExchange('binance', { key: '', secret: '', publicDataOnly: true }, new FrameStore());
    exchanges.push(value);
    const rejection = new Error('order serializer failed');
    Object.defineProperty(rejection, 'kind', {
      get() {
        throw new Error('kind getter');
      },
    });
    Object.assign(value as unknown as Record<string, unknown>, {
      capabilityRecord: JSON.parse(engineCapabilities('binance')),
      host: { command: () => Promise.reject(rejection), dispose: () => {}, flush: () => {} },
    });
    const command = (value as unknown as { command: (c: { op: string }, o: object) => Promise<unknown> }).command;
    await expect(command({ op: 'placeOrders' }, { timeoutMs: 5_000 })).rejects.toBe(rejection);
  });
});

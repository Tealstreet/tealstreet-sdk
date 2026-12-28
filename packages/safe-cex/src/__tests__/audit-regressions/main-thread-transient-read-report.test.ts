import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { EngineHost, ExchangeError } from '@tealstreet/safe-cex-wasm/host';
import { BaseExchange } from '../../exchanges/base';
import { PAGE_MARKETS_MISSING, RustEngineExchange, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { setTelemetrySink } from '../../telemetry';
import { engineCapabilities } from '../fixtures/engineCapabilities';

// Sentry TEALSTREET-NEXT-EGZ: page-engine read timeouts are still reported, but a listed
// read whose failure is transport-only carries `transient_read_op` so the host sink alone
// decides whether to demote it. A timeout with no command can be a write refusal
// (PAGE_MARKETS_MISSING, the startup write wait), so only the op is positive evidence.
const exchanges: { dispose(): void }[] = [];
const timeout = (message = 'Relay or network request timed out', fields: Record<string, unknown> = {}) =>
  new ExchangeError(message, { message, kind: 'timeout', outcome: 'notSent', ...fields });

let captureException: ReturnType<typeof vi.fn<(error: unknown, context: { tags?: Record<string, unknown> }) => void>>;
beforeEach(() => {
  for (const method of ['error', 'warn', 'trace'] as const) vi.spyOn(console, method).mockImplementation(() => {});
  captureException = vi.fn<(error: unknown, context: { tags?: Record<string, unknown> }) => void>();
  setTelemetrySink({ captureException });
});
afterEach(() => {
  for (const value of exchanges.splice(0)) value.dispose();
  setTelemetrySink({});
  vi.restoreAllMocks();
});

const exchangeErrorLogged = () =>
  vi.mocked(console.error).mock.calls.some(([first]) => String(first).includes('exchange error'));
const reportedTags = () => {
  expect(captureException).toHaveBeenCalledOnce();
  return captureException.mock.calls[0][1].tags ?? {};
};

describe('BaseExchange.emitAndLogError on the main thread', () => {
  it('still reports a read its caller marked transient, logging it at warning level', () => {
    const current = new BaseExchange(
      'hyperliquid',
      { key: '', secret: '', publicDataOnly: true, tuning: { consoleLogging: false } },
      new FrameStore(),
    );
    exchanges.push(current);
    current.emitAndLogError(timeout(), undefined, {
      transientRead: true,
      sentryTags: { transient_read_op: 'fetchCandles' },
    });
    expect(reportedTags()).toMatchObject({ transient_read_op: 'fetchCandles', error_kind: 'timeout' });
    expect(exchangeErrorLogged()).toBe(false);
    expect(console.warn).toHaveBeenCalled();
  });
});

describe('RustEngineExchange command reports', () => {
  const rust = (reject: unknown) => {
    setWasmEngineLoader(() => new Promise(() => {}));
    const value = new RustEngineExchange(
      'hyperliquid',
      { key: '', secret: '', publicDataOnly: true },
      new FrameStore(),
    );
    exchanges.push(value);
    Object.assign(value as unknown as Record<string, unknown>, {
      capabilityRecord: JSON.parse(engineCapabilities('hyperliquid')),
      host: { command: () => Promise.reject(reject), dispose: () => {}, flush: () => {} },
    });
    return value as unknown as {
      command: (command: { op: string }) => Promise<unknown>;
      reportCommandError: (error: unknown) => void;
      findOrderByClientOrderId: (symbol: string, clientOrderId: string) => Promise<unknown>;
    };
  };

  // TEAL-797: the lookup settles a send whose answer was lost. Its caller owns that unknown
  // outcome; a raw "HTTP admission deadline expired" toast beside it read as the order failing.
  it('leaves a failed client-order-ID lookup to its caller', async () => {
    const error = timeout('HTTP admission deadline expired');
    await expect(rust(error).findOrderByClientOrderId('BTC-PERP', '0x01')).rejects.toBe(error);
    expect(captureException).not.toHaveBeenCalled();
    expect(exchangeErrorLogged()).toBe(false);
  });

  it.each([
    ['fetchCandles', 'timeout', 'notSent'],
    ['fetchOptionChain', 'network', 'notSent'],
    ['refreshMarkets', 'timeout', undefined],
  ])('tags a transport failure of %s (%s, outcome %s) and still reports it', async (op, kind, outcome) => {
    const error = timeout(undefined, { kind, outcome });
    await expect(rust(error).command({ op })).rejects.toBe(error);
    expect(reportedTags()).toMatchObject({ transient_read_op: op });
    expect(exchangeErrorLogged()).toBe(false);
  });

  it.each([
    ['an unknown outcome', 'fetchCandles', { outcome: 'unknown' }],
    ['a non-transport kind', 'fetchCandles', { kind: 'rejected', outcome: 'rejected' }],
    ['a write op', 'setLeverage', {}],
    ['an op outside the read set', 'registerCancelChecks', {}],
  ])('reports %s untagged', async (_name, op, fields) => {
    const error = timeout(undefined, fields);
    await expect(rust(error).command({ op })).rejects.toBe(error);
    expect(reportedTags()).not.toHaveProperty('transient_read_op');
    expect(exchangeErrorLogged()).toBe(true);
  });

  it.each([
    ['missing page markets', PAGE_MARKETS_MISSING],
    [
      'the startup write wait',
      'hyperliquid placeOrder was not sent: the account did not load within 30s. Retry once it loads.',
    ],
  ])('reports %s, a timeout refusal with no command, untagged', (_name, message) => {
    rust(undefined).reportCommandError(timeout(message));
    expect(reportedTags()).not.toHaveProperty('transient_read_op');
    expect(exchangeErrorLogged()).toBe(true);
  });
});

// Sentry TEALSTREET-NEXT-EQV/EQZ: the page engine's host rejects a read whose request was never
// answered with its closed transport text. It must classify like the worker path, so a listed read
// is tagged for the sink's EGZ policy while an order or cancel keeps its untagged error report.
describe('RustEngineExchange page-engine transport failures', () => {
  const pageEngine = (message: string) => {
    const engine = {
      // The engine's CommandFailed wire shape: legacy text plus an untyped VenueError detail.
      command: (json: string) =>
        JSON.stringify([{ op: 'done', command: JSON.parse(json).command, error: message, detail: { message } }]),
    };
    const host = new EngineHost(
      engine as never,
      { now: () => 0, setTimeout: () => 0, clearTimeout: () => {} } as never,
      {},
      { commandTimeoutMs: 1_000 },
    );
    setWasmEngineLoader(() => new Promise(() => {}));
    const value = new RustEngineExchange('okx', { key: '', secret: '', publicDataOnly: true }, new FrameStore());
    exchanges.push(value);
    Object.assign(value as unknown as Record<string, unknown>, {
      capabilityRecord: JSON.parse(engineCapabilities('okx')),
      host: { command: (command: unknown) => host.command(command as never), dispose: () => {}, flush: () => {} },
    });
    return value as unknown as { command: (command: { op: string }) => Promise<unknown> };
  };

  it.each([
    ['HTTP transport request failed (cause: disconnect)', 'network'],
    ['HTTP transport request failed (cause: direct-fetch)', 'network'],
    ['Request timed out', 'timeout'],
  ])('tags a candle read failing with %s as a transient read', async (message, kind) => {
    await expect(pageEngine(message).command({ op: 'fetchCandles' })).rejects.toMatchObject({ message, kind });
    expect(reportedTags()).toMatchObject({ transient_read_op: 'fetchCandles', error_kind: kind });
    expect(exchangeErrorLogged()).toBe(false);
  });

  it.each(['placeOrders', 'cancelOrders'])('reports a %s transport failure untagged, at error level', async (op) => {
    const message = 'HTTP transport request failed (cause: disconnect)';
    const error = await pageEngine(message)
      .command({ op })
      .catch((reason: unknown) => reason);
    expect(error).toMatchObject({ message, command: op });
    expect(error).not.toHaveProperty('kind');
    expect(reportedTags()).not.toHaveProperty('transient_read_op');
    expect(reportedTags()).not.toHaveProperty('error_kind');
    expect(exchangeErrorLogged()).toBe(true);
  });

  it('reports an answered candle read failure untagged, at error level', async () => {
    const message = 'HTTP transport request failed (cause: response-decode)';
    await expect(pageEngine(message).command({ op: 'fetchCandles' })).rejects.toThrow(message);
    expect(reportedTags()).not.toHaveProperty('transient_read_op');
    expect(exchangeErrorLogged()).toBe(true);
  });
});

// Sentry TEALSTREET-NEXT-ECD: a venue's kline rate limit is paced by the chart's shared history
// backoff, which owns its visibility. The command boundary leaves a warning breadcrumb only.
describe('RustEngineExchange rate-limited candle reads', () => {
  const rateLimited = (fields: Record<string, unknown> = {}) => {
    const message = 'Bybit klines: Too many visits. Exceeded the API Rate Limit.';
    return new ExchangeError(message, {
      message,
      kind: 'rateLimited',
      outcome: 'notSent',
      venueCode: '10006',
      ...fields,
    });
  };
  const rust = (reject: unknown, name: 'bybit' | 'phemex' = 'bybit') => {
    setWasmEngineLoader(() => new Promise(() => {}));
    const value = new RustEngineExchange(name, { key: '', secret: '', publicDataOnly: true }, new FrameStore());
    exchanges.push(value);
    Object.assign(value as unknown as Record<string, unknown>, {
      capabilityRecord: JSON.parse(engineCapabilities(name)),
      host: { command: () => Promise.reject(reject), dispose: () => {}, flush: () => {} },
    });
    const errors = vi.fn();
    value.on('error', errors);
    return { exchange: value as unknown as { command: (command: { op: string }) => Promise<unknown> }, errors };
  };

  it('rejects to its caller with no error event or report, leaving a warning', async () => {
    const error = rateLimited();
    const { exchange, errors } = rust(error);
    await expect(exchange.command({ op: 'fetchCandles' })).rejects.toBe(error);
    expect(errors).not.toHaveBeenCalled();
    expect(captureException).not.toHaveBeenCalled();
    expect(exchangeErrorLogged()).toBe(false);
    expect(vi.mocked(console.warn).mock.calls.flat().join(' ')).toContain('candle read rate limited');
  });

  it.each([
    "The account's request queue is full. Try again shortly.",
    'The account’s request queue is full. Try again shortly.',
  ])('leaves a warning for candle backpressure: %s', async (message) => {
    const error = new ExchangeError(message, { message, kind: 'internal' });
    const { exchange, errors } = rust(error, 'phemex');
    await expect(exchange.command({ op: 'fetchCandles' })).rejects.toBe(error);
    expect(errors).not.toHaveBeenCalled();
    expect(captureException).not.toHaveBeenCalled();
    expect(exchangeErrorLogged()).toBe(false);
    expect(vi.mocked(console.warn).mock.calls.flat().join(' ')).toContain('candle read rate limited');
  });

  it.each(['fetchOrderBook', 'placeOrders'])('still reports request queue backpressure for %s', async (op) => {
    const message = 'The account’s request queue is full. Try again shortly.';
    const error = new ExchangeError(message, { message, kind: 'internal' });
    const { exchange, errors } = rust(error);
    await expect(exchange.command({ op })).rejects.toBe(error);
    expect(errors).toHaveBeenCalledOnce();
    expect(captureException).toHaveBeenCalledOnce();
  });

  it.each([
    ['another read', 'fetchOrderBook', {}],
    ['a candle read failing for another kind', 'fetchCandles', { kind: 'rejected', outcome: 'rejected' }],
  ])('still reports %s', async (_name, op, fields) => {
    const error = rateLimited(fields);
    const { exchange, errors } = rust(error);
    await expect(exchange.command({ op })).rejects.toBe(error);
    expect(errors).toHaveBeenCalledOnce();
    expect(captureException).toHaveBeenCalledOnce();
  });
});

describe('RustEngineExchange invalid candle windows', () => {
  it.each([
    { from: NaN },
    { to: Infinity },
    { from: -1 },
    { limit: NaN },
    { from: 1_700_000_060_000, to: 1_700_000_000_000 },
  ])('returns no candles before waiting for markets: %j', async (invalid) => {
    setWasmEngineLoader(() => new Promise(() => {}));
    const exchange = new RustEngineExchange(
      'hyperliquid',
      { key: '', secret: '', publicDataOnly: true },
      new FrameStore(),
    );
    exchanges.push(exchange);
    Object.assign(exchange as unknown as Record<string, unknown>, {
      capabilityRecord: JSON.parse(engineCapabilities('hyperliquid')),
    });
    const errors = vi.fn();
    exchange.on('error', errors);
    await expect(exchange.fetchOHLCV({ symbol: 'BTCUSDT', interval: '1m', ...invalid })).resolves.toEqual([]);
    expect(errors).not.toHaveBeenCalled();
    expect(captureException).not.toHaveBeenCalled();
  });
});

// Sentry TEALSTREET-NEXT-EM8: a symbol the venue does not list (another venue's id, a delisting)
// has no klines. The chart that asked owns the visible no-data state; nothing is a Sentry event.
describe('RustEngineExchange unsupported candle reads', () => {
  const unlisted = (fields: Record<string, unknown> = {}) => {
    const message = 'Bybit klines: ENA-PERP is not a listed Bybit market';
    return new ExchangeError(message, { message, kind: 'unsupported', outcome: 'notSent', ...fields });
  };
  const rust = (reject: unknown) => {
    setWasmEngineLoader(() => new Promise(() => {}));
    const value = new RustEngineExchange('bybit', { key: '', secret: '', publicDataOnly: true }, new FrameStore());
    exchanges.push(value);
    Object.assign(value as unknown as Record<string, unknown>, {
      capabilityRecord: JSON.parse(engineCapabilities('bybit')),
      host: { command: () => Promise.reject(reject), dispose: () => {}, flush: () => {} },
    });
    const errors = vi.fn();
    value.on('error', errors);
    return { exchange: value as unknown as { command: (command: { op: string }) => Promise<unknown> }, errors };
  };

  it.each([
    ['refused before sending', {}],
    ['refused natively after a delisting', { outcome: undefined, venueCode: '10001' }],
  ])('rejects to its caller with no error event or report when %s', async (_name, fields) => {
    const error = unlisted(fields);
    const { exchange, errors } = rust(error);
    await expect(exchange.command({ op: 'fetchCandles' })).rejects.toBe(error);
    expect(errors).not.toHaveBeenCalled();
    expect(captureException).not.toHaveBeenCalled();
    expect(exchangeErrorLogged()).toBe(false);
    expect(vi.mocked(console.warn).mock.calls.flat().join(' ')).toContain('candle read unavailable');
  });

  it('still reports an unsupported failure of another op', async () => {
    const error = unlisted();
    const { exchange, errors } = rust(error);
    await expect(exchange.command({ op: 'fetchOrderBook' })).rejects.toBe(error);
    expect(errors).toHaveBeenCalledOnce();
    expect(captureException).toHaveBeenCalledOnce();
  });
});

import { afterEach, expect, expectTypeOf, it, vi } from 'vitest';

import { BaseExchange, type Exchange } from '../../exchanges/base';
import { RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { cancelTelemetryId, createCancelTelemetry, setTelemetrySink } from '../../telemetry';

const exchanges: BaseExchange[] = [];
const createExchange = (kind: 'base' | 'rust' = 'base'): BaseExchange => {
  const Exchange = kind === 'rust' ? RustEngineExchange : BaseExchange;
  const exchange = new Exchange('bybit', { key: '', secret: '', publicDataOnly: true }, new FrameStore());
  exchanges.push(exchange);
  return exchange;
};

afterEach(() => {
  exchanges.splice(0).forEach((exchange) => exchange.dispose());
  setTelemetrySink({});
  vi.unstubAllGlobals();
});

it('accepts external exchange implementations without page-engine telemetry', () => {
  expectTypeOf<Omit<Exchange, 'engineInstanceId'>>().toExtend<Exchange>();
  expectTypeOf<BaseExchange['engineInstanceId']>().toEqualTypeOf<string>();
});

it.each(['base', 'rust'] as const)(
  'keeps %s cancel telemetry out of the structured-clone worker bridge',
  async (kind) => {
    const exchange = createExchange(kind);
    const telemetry = createCancelTelemetry();
    const requests: unknown[] = [];
    exchange.on('callMethod', (event: { requestId: string; method: string; args: unknown[] }) => {
      requests.push(structuredClone(event));
      exchange.emitter.emit('callMethod:done', { requestId: event.requestId, success: true });
    });
    await exchange.callMethodInWorker('cancelOrders', [], telemetry);
    expect(requests).toEqual([expect.objectContaining({ method: 'cancelOrders', args: [[]] })]);
  },
);

it('mints frozen, distinct request identities and never inspects untrusted properties', () => {
  const first = createCancelTelemetry();
  const second = createCancelTelemetry();
  expect(Object.isFrozen(first)).toBe(true);
  expect(first.requestId).toMatch(/^[A-Za-z0-9_-]{21}$/);
  expect(second.requestId).not.toBe(first.requestId);
  expect(cancelTelemetryId(first)).toBe(first.requestId);
  const getter = vi.fn(() => {
    throw new Error('must not inspect caller data');
  });
  const forged = Object.defineProperty({}, 'requestId', { get: getter });
  expect(cancelTelemetryId(forged)).toBeUndefined();
  expect(cancelTelemetryId({ ...first })).toBeUndefined();
  expect(getter).not.toHaveBeenCalled();
});

it('gives identical account instances distinct stable opaque identities', () => {
  const first = createExchange();
  const second = createExchange();
  const instanceId = first.engineInstanceId;
  expect(instanceId).toMatch(/^[A-Za-z0-9_-]{21}$/);
  expect(second.engineInstanceId).not.toBe(instanceId);
  first.options = { ...first.options, testnet: true };
  first.dispose();
  expect(first.engineInstanceId).toBe(instanceId);
});

it.each([undefined, 0, -1, 1.5, NaN, Infinity, '1', Number.MAX_SAFE_INTEGER + 1])(
  'omits unavailable or invalid command identity %s without changing redaction',
  (commandId) => {
    const captureException = vi.fn();
    setTelemetrySink({ captureException });
    const exchange = createExchange();
    const error = Object.assign(new Error('refused'), { commandId, secret: 'private fixture' });
    exchange.emitAndLogError(error, undefined, { suppressConsoleLog: true });
    const [copy, context] = captureException.mock.calls[0];
    expect(context.engine).toEqual({ instanceId: exchange.engineInstanceId });
    expect(copy).not.toBe(error);
    expect(copy.secret).toBe('[REDACTED]');
    expect(error.secret).toBe('private fixture');
    expect(context.tags).toEqual({ exchange: 'bybit', module: 'Exchange', severity: 'error' });
    expect(context.extra).toEqual({
      originalMessage: 'refused',
      exchangeOptions: { testnet: undefined, publicDataOnly: true },
    });
  },
);

it('leaves worker error telemetry on its existing path', () => {
  vi.stubGlobal('window', undefined);
  vi.stubGlobal('self', {});
  const captureException = vi.fn();
  setTelemetrySink({ captureException });
  const exchange = createExchange();
  const listener = vi.fn();
  exchange.emitter.on('error', listener);
  exchange.emitAndLogError(new Error('refused'), undefined, { suppressConsoleLog: true });
  expect(captureException).not.toHaveBeenCalled();
  expect(listener.mock.calls[0][1].sentryData).not.toHaveProperty('engine');
});

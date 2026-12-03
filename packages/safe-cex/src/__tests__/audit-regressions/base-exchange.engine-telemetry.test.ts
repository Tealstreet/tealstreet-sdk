import { afterEach, expect, it, vi } from 'vitest';

import { BaseExchange } from '../../exchanges/base';
import { FrameStore } from '../../store/frameStore';
import { setTelemetrySink } from '../../telemetry';

const exchanges: BaseExchange[] = [];
const createExchange = () => {
  const exchange = new BaseExchange('bybit', { key: '', secret: '', publicDataOnly: true }, new FrameStore());
  exchanges.push(exchange);
  return exchange;
};

afterEach(() => {
  exchanges.splice(0).forEach((exchange) => exchange.dispose());
  setTelemetrySink({});
  vi.unstubAllGlobals();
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

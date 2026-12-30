import type { EngineEvent, WasmEngineLike } from '@tealstreet/safe-cex-wasm/host';
import type { WasmEngineModule } from '../../exchanges/rust/rust.exchange';
import type { ExchangeName } from '../../types';

import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import { nativeTransport } from '@tealstreet/safe-cex-wasm/host';
import { RustEngineExchange, setRustEngineTransport, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { shownReason } from '../../utils/shownReason';
import { consumerFrame } from '../cutover/consumerFrame';
import { engineCapabilities } from '../fixtures/engineCapabilities';

const TIMED_OUT = 'The exchange did not finish loading in time, so the key was not checked. Please try again.';
const WALLET = '0x1111111111111111111111111111111111111111';

const exchanges: RustEngineExchange[] = [];
beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  setRustEngineTransport(nativeTransport);
  exchanges.splice(0).forEach((exchange) => exchange.dispose());
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const account = (name: ExchangeName) => {
  const exchange = new RustEngineExchange(
    name,
    { key: WALLET, secret: 'fixture', passphrase: 'fixture', applicationId: WALLET },
    new FrameStore(),
  );
  exchange.emitter.on('error', () => {});
  exchanges.push(exchange);
  return exchange;
};

/** Loads a Derive engine whose start answers with `actions`. */
const engineWith = (actions: object[]) => {
  const empty = () => '[]';
  const engine = {
    capabilities: () => engineCapabilities('derive'),
    start: () => JSON.stringify(actions),
    command: empty,
    syncHostTime: empty,
    takeFrame: () => new Uint8Array(),
    snapshotFrame: () => new Uint8Array(),
    wsOpen: empty,
    wsMessage: empty,
    wsClose: empty,
    wsRouteExhausted: empty,
    httpStart: empty,
    httpChunk: empty,
    httpEnd: empty,
    httpFailed: empty,
    timer: empty,
  } as unknown as WasmEngineLike;
  const WasmEngine = vi.fn(function () {
    return engine;
  });
  setWasmEngineLoader(async () => ({ WasmEngine }) as unknown as WasmEngineModule);
};

/** Validates an account that never loads while its engine reports `events`. */
const timedOut = async (name: ExchangeName, events: Partial<EngineEvent>[]) => {
  const exchange = account(name);
  vi.spyOn(exchange, 'start').mockReturnValue(new Promise(() => {}));
  const result = exchange.validateAccount();
  const { receiveEvent } = exchange as unknown as { receiveEvent: (event: unknown) => void };
  for (const event of events) receiveEvent({ level: 'warn', message: '', ...event });
  await vi.advanceTimersByTimeAsync(45_000);
  return result;
};

const RETRY = 'Startup read failed; retry scheduled';

it.each<[string, ExchangeName, Partial<EngineEvent>[], string]>([
  ['no reason was given', 'derive', [], TIMED_OUT],
  [
    'the retry line follows the reason',
    'derive',
    [
      { code: 'request.failed', message: 'Derive: HTTP request failed' },
      { code: 'request.failed', message: RETRY, fields: { retryScheduled: true } },
    ],
    `${TIMED_OUT} Derive: HTTP request failed`,
  ],
  [
    'the last of several reasons counts',
    'bybit',
    [
      { code: 'request.failed', message: 'first' },
      { code: 'rate_limited', message: 'Bybit limited the reads' },
    ],
    `${TIMED_OUT} Bybit limited the reads`,
  ],
  [
    'the retry line itself carries the reason',
    'okx',
    [
      {
        code: 'request.failed',
        message: RETRY,
        fields: { retryScheduled: true, reason: 'Public discovery HTTP 503' },
      },
    ],
    `${TIMED_OUT} Public discovery HTTP 503`,
  ],
  [
    'a read that ran out of time is a reason too',
    'bybit',
    [{ code: 'request.failed', message: 'Bybit balance read timed out', fields: { kind: 'timeout' } }],
    `${TIMED_OUT} Bybit balance read timed out`,
  ],
  [
    'only the connection reported a failure',
    'bitget',
    [
      { code: 'http.request_failed', level: 'debug', message: 'HTTP request failed', fields: { kind: 'network' } },
      { code: 'request.failed', message: RETRY, fields: { retryScheduled: true } },
    ],
    `${TIMED_OUT} HTTP request failed`,
  ],
  [
    'a referral read is no part of loading',
    'hyperliquid',
    [{ code: 'request.failed', message: 'referral read failed', fields: { readKind: 'referral' } }],
    TIMED_OUT,
  ],
])('names the last reason when the check runs out of time: %s', async (_case, name, events, error) => {
  await expect(timedOut(name, events)).resolves.toEqual({ error, kind: 'timeout' });
});

const shown = async (message: string) =>
  (await timedOut('bybit', [{ code: 'request.failed', message }])).error.slice(TIMED_OUT.length + 1);

it('keeps the reason free of account data', async () => {
  const key = ['fixture', 'Key', '77'].join('');
  expect(await shown(`gateway failed jwt="${key}"`)).toBe('gateway failed jwt="[REDACTED]"');
  const url = await shown(`GET https://api.example.test/v5/account?api_key=${key}&signature=${key}&coin=BTC failed`);
  expect(url).toBe('GET https://api.example.test/v5/account failed');
  const body = await shown(`{"code":10003,"msg":"refused","apiKey":"${key}"}`);
  expect(JSON.parse(body)).toEqual({ code: 10003, msg: 'refused', apiKey: '[REDACTED]' });
  expect(await shown(`invalid api key ${key}`)).toBe('invalid api key [REDACTED]');
});

it('cuts a body of several KB to a short reason, after the scrubber', async () => {
  const long = await shown(`response did not contain the expected list: ${'not a list, '.repeat(500)}`);
  expect(Array.from(long)).toHaveLength(200);
  expect(long).toMatch(/^response did not contain the expected list: not a list, .*…$/);
  // The key straddles the cut: cut first, its start would no longer look like one.
  const key = 'a1B2c3D4'.repeat(6);
  const straddling = await shown(`${'busy '.repeat(37)}${key} ${'busy '.repeat(500)}`);
  expect(straddling).not.toContain('a1B2');
});

it.each([
  [`read refused: ${'busy, '.repeat(500_000)}`, /^read refused: busy, .*…$/],
  [`read refused: {"rows":[${'{"a":1},'.repeat(500_000)}`, /^read refused:$/],
  [`{"rows":[${'{"a":1},'.repeat(500_000)}`, /^HTTP request failed$/],
])('scrubs only the start of a huge body, and keeps its first words', (body, expected) => {
  const start = performance.now();
  expect(shownReason(body)).toMatch(expected);
  expect(performance.now() - start).toBeLessThan(3_000);
});

it.each([
  ['response did not contain the expected list: ', '<title>403 Forbidden</title>', 'HTTP 403'],
  ['Bybit read failed (HTTP 503): ', '<title>Unavailable</title>', 'HTTP 503'],
  ['', '<title>Just a moment...</title>', 'HTTP request failed'],
])('shows only the status of an HTML page: %s%s', async (before, title, expected) => {
  const page = `${before}<!DOCTYPE html><html><head>${title}</head><body>${'<p>Your address 203.0.113.7</p>'.repeat(200)}</body></html>`;
  expect(await shown(page)).toBe(expected);
});

it('never names a problem that is already over', async () => {
  const exchange = account('bybit');
  vi.spyOn(exchange, 'start').mockReturnValue(new Promise(() => {}));
  const { receiveEvent } = exchange as unknown as { receiveEvent: (event: unknown) => void };
  const failed = { code: 'request.failed', level: 'warn', message: 'Bybit is busy' };
  const http = {
    code: 'http.request_failed',
    level: 'debug',
    message: 'HTTP request failed',
    fields: { kind: 'network' },
  };
  receiveEvent(failed);
  receiveEvent(http);
  const first = exchange.validateAccount();
  await vi.advanceTimersByTimeAsync(45_000);
  expect((await first).error).toBe(TIMED_OUT);
});

it('forgets the reason once a section loads, not on an HTTP 200 that may carry an error', async () => {
  vi.useRealTimers();
  let request!: (packet: object) => Promise<{ body: unknown }>;
  const exchange = account('derive');
  const inner = exchange as unknown as {
    receiveEvent: (event: unknown) => void;
    applyEngineFrame: (frame: ArrayBuffer, recover: boolean) => void;
    lastLoadFailure?: string;
    host: { transport: { request: typeof request } };
    ensureHost: () => Promise<void>;
  };
  engineWith([]);
  setRustEngineTransport(
    () =>
      ({
        now: () => Date.now(),
        connect: () => ({ send() {}, close() {} }),
        request: async () => ({ status: 200, body: new Uint8Array() }),
        setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms),
        clearTimeout: (handle: ReturnType<typeof setTimeout>) => clearTimeout(handle),
      }) as never,
  );
  await inner.ensureHost();
  ({ request } = inner.host.transport);
  inner.receiveEvent({ code: 'request.failed', level: 'warn', message: 'busy' });
  expect(inner.lastLoadFailure).toBe('busy');
  await request({ method: 'POST', url: 'https://api.derive.xyz/v3/public/get_tickers', headers: {}, body: '{}' });
  expect(inner.lastLoadFailure).toBe('busy');
  const loaded = { markets: true, tickers: false, balance: false, orders: false, positions: false };
  inner.applyEngineFrame(consumerFrame({ loaded }), false);
  expect(inner.lastLoadFailure).toBeUndefined();
  inner.receiveEvent({ code: 'request.failed', level: 'warn', message: 'refused' });
  expect(inner.lastLoadFailure).toBe('refused');
});

it('keeps the venue reason for a slow start when the retry line follows it', () => {
  const exchange = account('derive');
  const { receiveEvent } = exchange as unknown as { receiveEvent: (event: unknown) => void };
  const retry = { code: 'request.failed', level: 'warn', message: RETRY, fields: { retryScheduled: true } };
  receiveEvent(retry);
  expect(exchange.lastReadFailure).toBe(RETRY);
  receiveEvent({ code: 'request.failed', level: 'warn', message: 'Derive: HTTP request failed' });
  receiveEvent(retry);
  expect(exchange.lastReadFailure).toBe('Derive: HTTP request failed');
});

it.each([
  ['Derive subaccount read refused: Session key not found', 'authInvalid'],
  ["Derive wallet has several subaccounts (9, 10); enter one in the account's Subaccount field", 'invalidInput'],
])('ends the check at once on a refused start: %s', async (message, kind) => {
  vi.useRealTimers();
  engineWith([{ op: 'startupFailed', detail: { message, kind } }]);
  await expect(account('derive').validateAccount()).resolves.toEqual({ error: message, kind });
});

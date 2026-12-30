import type { EngineEvent, WasmEngineLike } from '@tealstreet/safe-cex-wasm/host';
import type { WasmEngineModule } from '../../exchanges/rust/rust.exchange';
import type { ExchangeName } from '../../types';

import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import { RustEngineExchange, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { engineCapabilities } from '../fixtures/engineCapabilities';

const TIMED_OUT = 'The exchange did not finish loading in time, so the key was not checked. Please try again.';
const WALLET = '0x1111111111111111111111111111111111111111';

const exchanges: RustEngineExchange[] = [];
beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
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

it('redacts credentials in the reason it shows', async () => {
  const { error } = await timedOut('bybit', [{ code: 'request.failed', message: 'gateway failed jwt="fixture-jwt"' }]);
  expect(error).toContain('gateway failed');
  expect(error).not.toContain('fixture-jwt');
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
  const empty = () => '[]';
  const engine = {
    capabilities: () => engineCapabilities('derive'),
    start: () => JSON.stringify([{ op: 'startupFailed', detail: { message, kind } }]),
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
  await expect(account('derive').validateAccount()).resolves.toEqual({ error: message, kind });
});

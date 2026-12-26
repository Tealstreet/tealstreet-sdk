// @vitest-environment node
import type { EngineEvent, Transport } from '@tealstreet/safe-cex-wasm/host';
import type { ExchangeOptions } from '../types';

import { setImmediate } from 'node:timers';

import { IDBFactory } from 'fake-indexeddb';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { prepareRecordedHttp } from '../__tests__/support/managedHttp';

const INFO = 'https://api.hyperliquid.xyz/info';
const transports: Transport[] = [];
const packet = (request = 1, body = '{"type":"perpDexs"}') => ({
  request,
  method: 'POST',
  url: INFO,
  headers: { 'Content-Type': 'application/json' },
  body,
});
beforeEach(() => {
  vi.resetModules();
  vi.stubGlobal('indexedDB', new IDBFactory());
  vi.useFakeTimers({ toFake: ['Date', 'setTimeout', 'clearTimeout'] });
  vi.setSystemTime(1_000_000);
});
afterEach(() => {
  transports.splice(0).forEach((transport) => transport.dispose?.());
  vi.useRealTimers();
  vi.unstubAllGlobals();
});
const flush = async () => {
  for (let i = 0; i < 16; i++) await new Promise<void>((resolve) => setImmediate(resolve));
};
const setup = async (options: Partial<ExchangeOptions> = {}) => {
  const { createEngineTransport } = await import('./engine');
  const answer = new TextEncoder().encode('[null,{"name":"xyz"}]');
  const raw: Transport = {
    now: () => Date.now(),
    setTimeout: (callback, ms) => setTimeout(callback, ms),
    clearTimeout: (timer) => clearTimeout(timer as ReturnType<typeof setTimeout>),
    prepareHttp: prepareRecordedHttp,
    request: vi.fn(async (request) => {
      request.onHttpHandoff?.();
      return { status: 200, body: answer.slice() };
    }),
    connect: vi.fn(),
  };
  const transport = createEngineTransport('hyperliquid', { key: '', secret: '', ...options }, raw);
  transports.push(transport);
  const read = async (request = packet()) =>
    (await transport.prepareHttp!({ ...request, intent: 'public' })).bind(request).dispatch();
  return { transport, raw, answer, read };
};

it('replays byte-exact catalogues without another fetch or quota debit, even during Retry-After', async () => {
  const { raw, answer, read, transport } = await setup();
  expect((await read()).body).toEqual(answer);
  const { HyperliquidInfoBudget } = await import('./hyperliquidInfoBudget');
  await new HyperliquidInfoBudget().response('https://api.hyperliquid.xyz', 429, 'Retry-After: 30');
  expect((await read(packet(2))).body).toEqual(answer);
  expect(raw.request).toHaveBeenCalledTimes(1);
  expect(transport.startupDiagnostics().startup_info_in_flight).toBe('0');
  const privatePacket = { ...packet(3, '{"type":"clearinghouseState","user":"account"}'), timeoutMs: 50 };
  const waiting = Promise.allSettled([read(privatePacket)]);
  await flush();
  await vi.advanceTimersByTimeAsync(51);
  expect((await waiting)[0].status).toBe('rejected');
  expect(raw.request).toHaveBeenCalledTimes(1);
});

it.each(['leader', 'cached'])('binds a %s catalogue to its exact anonymous request', async (phase) => {
  const { read, transport, raw } = await setup();
  if (phase === 'cached') await read();
  const request = packet(2);
  const prepared = await transport.prepareHttp!({ ...request, intent: 'public' });
  expect(() => prepared.bind({ ...request, body: '{"type":"metaAndAssetCtxs","dex":"other"}' })).toThrow();
  expect(raw.request).toHaveBeenCalledTimes(phase === 'cached' ? 1 : 0);
});

it('cached dispatch remains single-use, abortable and bounded by the original deadline', async () => {
  const { read, transport } = await setup();
  await read();
  const request = { ...packet(2), timeoutMs: 50 };
  const prepared = await transport.prepareHttp!({ ...request, intent: 'public' });
  const bound = prepared.bind(request);
  await vi.advanceTimersByTimeAsync(51);
  expect(() => bound.dispatch()).toThrow();
  const next = packet(3);
  const once = (await transport.prepareHttp!({ ...next, intent: 'public' })).bind(next);
  await once.dispatch();
  expect(() => once.dispatch()).toThrow();
  const stop = new AbortController();
  const interrupted = { ...packet(4), signal: stop.signal };
  const abortable = (await transport.prepareHttp!({ ...interrupted, intent: 'public' })).bind(interrupted);
  stop.abort();
  expect(() => abortable.dispatch()).toThrow();
});

it('invalidating an origin forces a new physical catalogue read', async () => {
  const { read, transport, raw } = await setup();
  await read();
  transport.invalidateCatalogue();
  await flush();
  await read(packet(2));
  expect(raw.request).toHaveBeenCalledTimes(2);
});

it('returned network bytes cannot be mutated into the shared cache', async () => {
  const { read, answer } = await setup();
  const first = await read();
  expect(first.body).toEqual(answer);
  (first.body as Uint8Array).set(new TextEncoder().encode('[null,{"name":"abc"}]'));
  await flush();
  const next = await read(packet(2));
  expect(next.body).toEqual(answer);
});
it('cached preparation does not serve bytes after the payload TTL', async () => {
  const { read, transport, raw } = await setup();
  await read();
  await flush();
  const req = packet(2);
  const prepared = await transport.prepareHttp!({ ...req, intent: 'public' });
  const bound = prepared.bind(req);
  await vi.advanceTimersByTimeAsync(5001);
  expect(bound.ready()).toBe(false);
  expect(() => bound.dispatch()).toThrow();
  expect(raw.request).toHaveBeenCalledTimes(1);
});

it('ordinary TTL lookup refreshes and unchanged returned bytes replay exactly', async () => {
  const { read, answer, raw } = await setup();
  expect((await read()).body).toEqual(answer);
  await flush();
  await vi.advanceTimersByTimeAsync(4999);
  expect((await read(packet(2))).body).toEqual(answer);
  expect(raw.request).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(2);
  expect((await read(packet(3))).body).toEqual(answer);
  expect(raw.request).toHaveBeenCalledTimes(2);
});
it('real transport follower bypasses a stalled leader within the lease bound', async () => {
  const { read, answer, raw } = await setup();
  let release!: (r: { status: number; body: Uint8Array }) => void;
  (raw.request as ReturnType<typeof vi.fn>).mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        release = resolve;
      }),
  );
  const first = read();
  const firstOutcome = Promise.allSettled([first]);
  for (let i = 0; i < 8 && (raw.request as ReturnType<typeof vi.fn>).mock.calls.length === 0; i++) await flush();
  expect(raw.request).toHaveBeenCalledTimes(1);
  let done = false;
  const second = read(packet(2)).then((r) => {
    done = true;
    return r;
  });
  for (let i = 0; i < 31; i++) {
    await flush();
    await vi.advanceTimersByTimeAsync(100);
  }
  expect(done).toBe(true);
  expect((await second).body).toEqual(answer);
  expect(raw.request).toHaveBeenCalledTimes(2);
  release({ status: 200, body: new TextEncoder().encode('[null,{"name":"old"}]') });
  expect((await firstOutcome)[0].status).toBe('fulfilled');
  await flush();
  expect((await read(packet(3))).body).toEqual(answer);
  expect(raw.request).toHaveBeenCalledTimes(2);
});

it('refuses a cached handoff after the wall clock rolls behind its publication', async () => {
  const { read, transport, raw } = await setup();
  await read();
  await flush();
  const request = packet(2);
  const bound = (await transport.prepareHttp!({ ...request, intent: 'public' })).bind(request);
  vi.setSystemTime(Date.now() - 1000);
  expect(bound.ready()).toBe(false);
  expect(() => bound.dispatch()).toThrow();
  expect(raw.request).toHaveBeenCalledTimes(1);
});

describe('passive preparation stage observations', () => {
  beforeEach(async () => {
    // Keep real storage tasks and cold module setup outside the unchanged 5 s case budget.
    vi.useRealTimers();
    await import('./engine');
  });

  it('observes direct public preparation stages without changing the physical request', async () => {
    const { transport, raw, answer } = await setup();
    const stages: [string, string | undefined][] = [];
    const request = {
      ...packet(),
      onPreparationStage: (stage: string, route?: string) => {
        stages.push([stage, route]);
      },
    };
    const result = await (await transport.prepareHttp!({ ...request, intent: 'public' })).bind(request).dispatch();
    expect(result.body).toEqual(answer);
    expect(raw.request).toHaveBeenCalledOnce();
    expect(stages).toContainEqual(['route_resolve', 'direct']);
    expect(stages.map(([stage]) => stage)).toEqual(
      expect.arrayContaining(['catalogue_wait', 'transport_prepare', 'budget_wait']),
    );
    expect(stages.some(([stage]) => stage === 'proxy_token' || stage === 'tunnel')).toBe(false);
  });

  it('a throwing diagnostic observer cannot prevent a healthy public request', async () => {
    const { transport, raw, answer } = await setup();
    const request = {
      ...packet(),
      onPreparationStage: () => {
        throw new Error('PRIVATE_OBSERVER');
      },
    };
    const result = await (await transport.prepareHttp!({ ...request, intent: 'public' })).bind(request).dispatch();
    expect(result.body).toEqual(answer);
    expect(raw.request).toHaveBeenCalledOnce();
  });
});

it.each([
  [{}, 'account-worker'],
  [{ publicDataOnly: true }, 'public-only'],
  [{ workerMirror: true }, 'page-frame-fed-writer'],
] as const)('attributes physical sends from transport options %j to %s', async (options, owner) => {
  const { read } = await setup(options);
  await read(packet(1, '{"type":"clearinghouseState"}'));
  const { HyperliquidInfoBudget } = await import('./hyperliquidInfoBudget');
  const budget = new HyperliquidInfoBudget();
  await budget.response('https://api.hyperliquid.xyz', 429, 'Retry-After: 30');
  const refusal = await budget
    .wait('https://api.hyperliquid.xyz', '{}', Date.now() + 1000, new AbortController().signal)
    .catch((error: unknown) => error);
  expect(refusal).toMatchObject({
    admission: {
      info_spend_1_owner: owner,
      info_spend_1_class: 'normal',
      info_spend_1_count: 1,
      info_spend_1_weight: 2,
      info_spend_1_ms: 120,
      info_spend_1_engines: 1,
    },
  });
});

it('does not attribute a fetch that expires after ready before dispatch', async () => {
  const { createEngineTransport } = await import('./engine');
  const { prepareFetch } = await import('../../../../sdk-rs/hosts/wasm/js/managed-http.mjs');
  const fetcher = vi.fn();
  const raw: Transport = {
    now: () => Date.now(),
    setTimeout: (callback, ms) => setTimeout(callback, ms),
    clearTimeout: (timer) => clearTimeout(timer as ReturnType<typeof setTimeout>),
    connect: vi.fn(),
    request: vi.fn(),
    prepareHttp: (request) => {
      const prepared = prepareFetch(request, fetcher);
      return {
        bind(packet) {
          const inner = prepared.bind(packet);
          return {
            ready: () => inner.ready(),
            dispatch() {
              expect(inner.ready()).toBe(true);
              vi.setSystemTime(Date.now() + 1000);
              return inner.dispatch();
            },
          };
        },
      };
    },
  };
  const transport = createEngineTransport('hyperliquid', { key: '', secret: '' }, raw);
  transports.push(transport);
  const request = { ...packet(7, '{"type":"allMids"}'), timeoutMs: 1000 };
  const prepared = await transport.prepareHttp!({ ...request, intent: 'public' });
  const bound = prepared.bind(request);
  expect(bound.ready()).toBe(true);
  await expect(Promise.resolve().then(() => bound.dispatch())).rejects.toThrow('HTTP request cancelled by the engine');
  expect(fetcher).not.toHaveBeenCalled();
  await flush();
  const { HyperliquidInfoBudget } = await import('./hyperliquidInfoBudget');
  const budget = new HyperliquidInfoBudget();
  await budget.response('https://api.hyperliquid.xyz', 429, 'Retry-After: 30');
  const refusal = await budget
    .wait('https://api.hyperliquid.xyz', '{}', Date.now() + 1000, new AbortController().signal)
    .catch((error: unknown) => error);
  expect(refusal).toMatchObject({ cause: 'info_admission' });
  expect((refusal as { admission: object }).admission).not.toHaveProperty('info_spend_1_owner');
});

it('attributes direct request() only when native fetch is actually invoked', async () => {
  vi.spyOn(console, 'info').mockImplementation(() => undefined);
  const { nativeTransport } = await import('@tealstreet/safe-cex-wasm/host');
  const { createEngineTransport } = await import('./engine');
  const fetcher = vi.fn(async () => new Response('[]', { status: 200 }));
  vi.stubGlobal('fetch', fetcher);
  const native = nativeTransport();
  let invalid = true;
  const raw = {
    ...native,
    request: (request: Parameters<Transport['request']>[0]) =>
      native.request({
        ...request,
        headers: invalid ? { 'invalid header': 'fixture' } : request.headers,
      }),
  };
  const transport = createEngineTransport('hyperliquid', { key: '', secret: '', publicDataOnly: true }, raw);
  transports.push(transport);
  const request = packet(10, '{"type":"allMids"}');
  await expect(transport.request(request)).rejects.toThrow();
  expect(fetcher).not.toHaveBeenCalled();
  invalid = false;
  await transport.request({ ...request, request: 11 });
  expect(fetcher).toHaveBeenCalledTimes(1);
  await flush();
  const { HyperliquidInfoBudget } = await import('./hyperliquidInfoBudget');
  const budget = new HyperliquidInfoBudget();
  await budget.response('https://api.hyperliquid.xyz', 429, 'Retry-After: 30');
  const refusal = await budget
    .wait('https://api.hyperliquid.xyz', '{}', Date.now() + 90, new AbortController().signal)
    .catch((error: unknown) => error);
  expect(refusal).toMatchObject({ admission: { info_spend_1_count: 1, info_spend_1_ms: 120 } });
});

it('preserves dispatch refusal attribution through the production requests-log and host composition', async () => {
  vi.spyOn(console, 'info').mockImplementation(() => undefined);
  const { EngineHost } = await import('@tealstreet/safe-cex-wasm/host');
  const { withRequestsLog } = await import('./requestsLog');
  const { HyperliquidInfoBudget } = await import('./hyperliquidInfoBudget');
  const { transport, raw } = await setup();
  const budget = new HyperliquidInfoBudget();
  const signal = new AbortController().signal;
  const grant = await budget.wait(
    'https://api.hyperliquid.xyz',
    '{"type":"allMids"}',
    Date.now() + 20_000,
    signal,
    'reconciliation',
  );
  await budget.admitDispatch('https://api.hyperliquid.xyz', grant, Date.now() + 20_000, signal, () => 0);
  const logged = withRequestsLog(transport, 'hyperliquid', vi.fn());
  const wire = { ...packet(7, '{"type":"allMids"}'), headers: [], timeoutMs: 1000 };
  const token = 'p2:1:7:18446744073709551615:1';
  const permit = 'r2:1:7:18446744073709551615:1:1';
  let pause: Promise<void> | undefined;
  const engine = {
    start: () =>
      JSON.stringify([{ op: 'managedHttp', phase: 'prepare', preparation: token, intent: 'public', packet: wire }]),
    httpPreparationPending: () => true,
    httpPrepared: vi.fn(() => {
      pause = budget.response('https://api.hyperliquid.xyz', 429, 'Retry-After: 30');
      return JSON.stringify([{ op: 'managedHttp', phase: 'bind', preparation: token, permit, packet: wire }]);
    }),
    httpPreparationFailed: vi.fn(() => ''),
    httpClaim: vi.fn(() => '{"status":"released"}'),
    prepareDispatch: () => '',
    httpFailed: vi.fn(() => ''),
  };
  const events: EngineEvent[] = [];
  const host = new EngineHost(engine as never, logged, { onEvent: (event) => events.push(event) });
  try {
    host.start();
    await flush();
    await pause;
    await flush();
    expect(engine.httpPrepared).toHaveBeenCalledOnce();
    expect(raw.request).not.toHaveBeenCalled();
    expect(engine.httpClaim).not.toHaveBeenCalled();
    expect(engine.httpFailed).not.toHaveBeenCalled();
    expect(engine.httpPreparationFailed.mock.calls[0]?.slice(0, 2)).toEqual([token, 'infoAdmissionTimedOut']);
    expect(events).toContainEqual(
      expect.objectContaining({
        code: 'http.request_failed',
        fields: expect.objectContaining({
          kind: 'timeout',
          cause: 'info_admission',
          info_admission_stage: 'dispatch',
          info_spend_1_class: 'reconciliation',
          info_spend_1_owner: 'public-only',
          info_spend_1_count: 1,
          info_spend_1_ms: 120,
        }),
      }),
    );
  } finally {
    host.dispose();
  }
});

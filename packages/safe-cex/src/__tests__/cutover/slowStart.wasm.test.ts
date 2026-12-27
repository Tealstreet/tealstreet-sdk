// @vitest-environment node
import type { HttpResponse, Transport } from '@tealstreet/safe-cex-wasm/host';

import { afterEach, expect, it, vi } from 'vitest';

import { loadNodeEngine } from '../../exchanges/rust/loadNodeEngine';
import { setRustEngineTransport, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { ExchangeWorker } from '../../webworker/ExchangeWorker';
import { setMainAcceptsFrames } from '../../webworker/frameForwarding';
import { realVenue } from './realVenue';

vi.mock('../../utils/virtualClock', async (original) => {
  const actual = await original<typeof import('../../utils/virtualClock')>();
  return { ...actual, virtualClock: { ...actual.virtualClock, start: async () => {} } };
});

let worker: ExchangeWorker | undefined;
let input: ReturnType<typeof realVenue> | undefined;
afterEach(() => {
  worker?.dispose();
  input?.dispose();
  setMainAcceptsFrames(false);
  vi.useRealTimers();
});

/** Both halves of TEAL-119: Bybit's page timeouts must fit the worker's 120 s without a finished read. */
it('loads Bybit in one engine when the full page times out and each smaller page takes 60 s', async () => {
  vi.useFakeTimers({ toFake: ['Date', 'performance', 'setTimeout', 'clearTimeout', 'setInterval', 'clearInterval'] });
  const recorded = realVenue('bybit');
  input = recorded;
  const asked: string[] = [];
  const transport: Transport = {
    ...recorded.transport,
    async request(packet) {
      const url = new URL(packet.url);
      if (!url.pathname.endsWith('/instruments-info') || url.searchParams.has('status'))
        return recorded.transport.request(packet);
      const limit = url.searchParams.get('limit');
      const second = url.searchParams.has('cursor');
      asked.push(`${limit}${second ? ' after the first page' : ''}`);
      if (limit === '1000') return new Promise<HttpResponse>(() => {});
      await new Promise((resolve) => setTimeout(resolve, 60_000));
      // The recorded list, split over two pages.
      url.searchParams.set('limit', '1000');
      url.searchParams.delete('cursor');
      const response = await recorded.transport.request({ ...packet, url: url.toString() });
      const payload = JSON.parse(new TextDecoder().decode(response.body as Uint8Array));
      const { list } = payload.result;
      const half = Math.ceil(list.length / 2);
      payload.result.list = second ? list.slice(half) : list.slice(0, half);
      payload.result.nextPageCursor = second ? '' : 'first%3DA%26last%3DB';
      return { ...response, body: new TextEncoder().encode(JSON.stringify(payload)) };
    },
  };
  setWasmEngineLoader(loadNodeEngine);
  setRustEngineTransport(() => transport);
  setMainAcceptsFrames(true);
  const messages: Array<{ op: string; data: unknown }> = [];
  const ctx = { postMessage: (message: { op: string; data: unknown }) => messages.push(message) };
  worker = new ExchangeWorker(
    ctx as unknown as Worker,
    'slow-bybit',
    'bybit',
    recorded.options,
    {} as never,
    {} as never,
    'slow-session',
  );
  let started: boolean | undefined;
  void worker.start().then((result) => (started = result));
  await vi.advanceTimersByTimeAsync(160_000);
  expect(started).toBeUndefined();
  await vi.advanceTimersByTimeAsync(10_000);
  expect(started).toBe(true);
  // One engine: a second would ask for the full page again.
  expect(asked).toEqual(['1000', '250', '250 after the first page']);
  expect(worker.store.markets.length).toBeGreaterThan(1);
  // No start message: only the engine's own 60 s report of what it still waits for.
  const shown = messages.filter(({ op }) => op === 'error' || op === 'warning');
  expect(shown.map(({ data }) => (data as [string, { engineEvent?: { code: string } }])[1].engineEvent?.code)).toEqual([
    'startup.incomplete',
  ]);
});

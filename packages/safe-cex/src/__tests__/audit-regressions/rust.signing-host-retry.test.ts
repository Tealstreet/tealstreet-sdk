import type { WasmEngineLike } from '@tealstreet/safe-cex-wasm/host';
import type { WasmEngineModule } from '../../exchanges/rust/rust.exchange';

// @vitest-environment node
import { afterEach, expect, it, vi } from 'vitest';

import { loadNodeEngine } from '../../exchanges/rust/loadNodeEngine';
import { RustEngineExchange, setRustEngineTransport, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { virtualClock } from '../../utils/virtualClock';
import { engineCapabilities } from '../fixtures/engineCapabilities';

const exchanges: RustEngineExchange[] = [];
afterEach(() => {
  exchanges.splice(0).forEach((exchange) => exchange.dispose());
  setWasmEngineLoader(loadNodeEngine);
  setRustEngineTransport();
  vi.restoreAllMocks();
});

const idle = () => '[]';
const engine = (): WasmEngineLike => ({
  capabilities: () => engineCapabilities('binance'),
  syncHostTime: () => true,
  start: idle,
  command: idle,
  wsOpen: idle,
  wsMessage: idle,
  wsClose: idle,
  wsRouteExhausted: idle,
  httpStart: idle,
  httpChunk: idle,
  httpEnd: idle,
  httpFailed: idle,
  timer: idle,
  takeFrame: () => undefined,
  snapshotFrame: () => new Uint8Array(),
});

/** A hosted signing exchange whose engine module loads through `loads`, on a controlled monotonic clock. */
function signingExchange(construct: () => WasmEngineLike = engine) {
  let monotonic = 0;
  vi.spyOn(performance, 'now').mockImplementation(() => monotonic);
  const loads = vi.fn(async () => ({
    WasmEngine: function () {
      return construct();
    } as unknown as WasmEngineModule['WasmEngine'],
  }));
  setWasmEngineLoader(loads);
  setRustEngineTransport();
  const exchange = new RustEngineExchange('binance', { key: 'fixture', secret: 'fixture' }, new FrameStore());
  exchanges.push(exchange);
  const internal = exchange as unknown as { ensureSigningHost(): Promise<void>; host?: unknown };
  return { internal, loads, advance: (ms: number) => (monotonic += ms) };
}

it('builds the signing host again after a clock wait that timed out (backoff, then retry)', async () => {
  const clockTimeout = new Error('Clock synchronization did not arrive from the host');
  vi.spyOn(virtualClock, 'start').mockRejectedValueOnce(clockTimeout).mockResolvedValue();
  const { internal, loads, advance } = signingExchange();

  await expect(internal.ensureSigningHost()).rejects.toBe(clockTimeout);
  // Within the backoff the failure answers at once, without another module load or clock wait.
  await expect(internal.ensureSigningHost()).rejects.toBe(clockTimeout);
  expect(loads).toHaveBeenCalledTimes(1);

  advance(1_000);
  await expect(internal.ensureSigningHost()).resolves.toBeUndefined();
  expect(loads).toHaveBeenCalledTimes(2);
  expect(internal.host).toBeDefined();
  // Built once, the host is shared again.
  await expect(internal.ensureSigningHost()).resolves.toBeUndefined();
  expect(loads).toHaveBeenCalledTimes(2);
});

it('doubles the backoff on each failed attempt, up to its cap', async () => {
  const clockTimeout = new Error('Clock synchronization did not arrive from the host');
  vi.spyOn(virtualClock, 'start').mockRejectedValue(clockTimeout);
  const { internal, loads, advance } = signingExchange();

  await expect(internal.ensureSigningHost()).rejects.toBe(clockTimeout);
  for (const wait of [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000]) {
    advance(wait - 1);
    await expect(internal.ensureSigningHost()).rejects.toBe(clockTimeout);
    const before = loads.mock.calls.length;
    advance(1);
    await expect(internal.ensureSigningHost()).rejects.toBe(clockTimeout);
    expect(loads).toHaveBeenCalledTimes(before + 1);
  }
});

it('keeps a failure after the signer setup was consumed, since it cannot be built again', async () => {
  vi.spyOn(virtualClock, 'start').mockResolvedValue();
  const refused = new Error('engine construction refused');
  const { internal, loads, advance } = signingExchange(() => {
    throw refused;
  });

  await expect(internal.ensureSigningHost()).rejects.toBe(refused);
  advance(60_000);
  await expect(internal.ensureSigningHost()).rejects.toBe(refused);
  expect(loads).toHaveBeenCalledTimes(1);
});

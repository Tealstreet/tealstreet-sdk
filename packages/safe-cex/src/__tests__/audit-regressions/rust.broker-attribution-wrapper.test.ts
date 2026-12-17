import type { WasmEngineLike } from '@tealstreet/safe-cex-wasm/host';
import type { WasmEngineModule } from '../../exchanges/rust/rust.exchange';

import { afterEach, expect, it, vi } from 'vitest';

import { RustEngineExchange, setWasmEngineLoader } from '../../exchanges/rust/rust.exchange';
import { FrameStore } from '../../store/frameStore';
import { consumerFrame } from '../cutover/consumerFrame';
import { nativeFixture } from '../cutover/nativeFixture';
import { engineCapabilities } from '../fixtures/engineCapabilities';
import { installNativeStartupFrames } from './rust.native-startup.fixtures';

afterEach(() => vi.unstubAllEnvs());

/** The JSON options a BloFin account hands the wasm engine at construction. */
const constructedOptions = async (options: Record<string, unknown>) => {
  const noop = () => '[]';
  const nativeLoaded = { markets: true, tickers: true, balance: true, orders: true, positions: true };
  const engine: WasmEngineLike = {
    capabilities: () => engineCapabilities('blofin'),
    start: noop,
    command: noop,
    takeFrame: () => new Uint8Array(consumerFrame({ loaded: nativeLoaded })),
    snapshotFrame: () => new Uint8Array(),
    wsOpen: noop,
    wsMessage: noop,
    wsClose: noop,
    wsRouteExhausted: noop,
    httpStart: noop,
    httpChunk: noop,
    httpEnd: noop,
    httpFailed: noop,
    timer: noop,
  };
  const construct = vi.fn(function (_venue: string, _options: string) {
    return engine;
  });
  setWasmEngineLoader(async () => ({ WasmEngine: construct as unknown as WasmEngineModule['WasmEngine'] }));
  const store = new FrameStore();
  installNativeStartupFrames(engine, store);
  store.apply(
    nativeFixture(
      { loaded: nativeLoaded },
      store.markets.map((row) => row.symbol),
    ),
  );
  const exchange = new RustEngineExchange(
    'blofin',
    { key: 'fixture-key', secret: 'fixture-secret', passphrase: 'fixture-pass', ...options },
    store,
  );
  try {
    await exchange.start();
    return JSON.parse(construct.mock.calls[0][1]);
  } finally {
    exchange.dispose();
  }
};

it.each([
  ['production', false, true],
  ['production', true, true],
  ['development', true, true],
  ['development', false, false],
] as const)(
  'BloFin broker attribution preserves TS policy in %s with proxy=%s',
  async (environment, tealstreetProxy, attributed) => {
    vi.stubEnv('NODE_ENV', environment);
    expect((await constructedOptions({ tealstreetProxy })).brokerAttribution).toBe(attributed);
  },
);

// TEAL-634: a referred account's affiliate BrokerID reaches the engine; the venue validates it.
it('forwards a per-account BloFin BrokerID to the engine options', async () => {
  vi.stubEnv('NODE_ENV', 'production');
  expect((await constructedOptions({ extra: { blofinBrokerId: 'AffiliateBroker02' } })).extra.blofinBrokerId).toBe(
    'AffiliateBroker02',
  );
  expect((await constructedOptions({})).extra).not.toHaveProperty('blofinBrokerId');
});

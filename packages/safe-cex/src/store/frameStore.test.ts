import type { StoreData } from '../generated/StoreData';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { nativeFixture, nativeStoreFrame } from '../__tests__/cutover/nativeFixture';
import positionProof from '../../../../sdk-rs/engine/tests/fixtures/position-proof-frames.json';
import fixtures from '../../../../sdk-rs/engine/tests/fixtures/store-frames.json';
import { PositionSide } from '../generated/PositionSide';
import { FrameApplyError, FrameStore } from './frameStore';

const frame = (bytes: number[]) => new Frame(Uint8Array.from(bytes).buffer);

it('preserves legacy loaded categories while absent completeness never proves flat', () => {
  const loaded = { markets: true, tickers: true, balance: true, orders: true, positions: true };
  const store = new FrameStore();
  expect(store.loaded).toEqual(Object.fromEntries(Object.keys(loaded).map((key) => [key, false])));
  store.ingest(frame(fixtures.ready), { snapshot: true });
  store.apply(nativeFixture({ loaded }));
  expect(store.loaded).toEqual(loaded);
  expect(store.loaded.positionsComplete).toBeUndefined();
  store.apply(nativeFixture({ loaded: { ...loaded, positionsComplete: true } }));
  expect(store.loaded.positionsComplete).toBe(true);
  store.apply(nativeFixture({ loaded }));
  expect(store.loaded).toEqual(loaded);
  expect(store.loaded.positionsComplete).toBeUndefined();
  store.reset();
  expect(Object.values(store.loaded).some(Boolean)).toBe(false);
  expect(store.loaded).not.toHaveProperty('positionsComplete');
});

it.each([
  ['orders', 'ordersStale'],
  ['positions', 'positionsStale'],
] as const)('reports stale %s only while they are loaded and marked', (list, stale) => {
  const loaded = { markets: true, tickers: true, balance: true, orders: true, positions: true };
  const store = new FrameStore();
  store.ingest(frame(fixtures.ready), { snapshot: true });
  store.apply(nativeFixture({ loaded: { ...loaded, [stale]: true } }));
  expect(store.loaded).toEqual({ ...loaded, [stale]: true });
  store.apply(nativeFixture({ loaded: { ...loaded, [list]: false, [stale]: true } }));
  expect(store.loaded).toEqual({ ...loaded, [list]: false });
  store.apply(nativeFixture({ loaded }));
  expect(store.loaded).toEqual(loaded);
});

it('names the symbols a stale order list is about, and none once it is stale for the account', () => {
  const stale = { markets: true, tickers: true, balance: true, orders: true, positions: true, ordersStale: true };
  const store = new FrameStore();
  store.ingest(frame(fixtures.ready), { snapshot: true });
  store.apply(nativeFixture({ loaded: stale, ordersStaleSymbols: ['BTCUSDT'] }));
  expect(store.loaded).toEqual(stale);
  expect(store.ordersStaleSymbols).toEqual(['BTCUSDT']);
  store.apply(nativeFixture({ loaded: stale }));
  expect(store.loaded).toEqual(stale);
  expect(store.ordersStaleSymbols).toBeUndefined();
  store.apply(nativeFixture({ loaded: { ...stale, ordersStale: false }, ordersStaleSymbols: ['BTCUSDT'] }));
  expect(store.ordersStaleSymbols).toBeUndefined();
});

it('names the only symbols a position list misses, and none once it proves nothing', () => {
  const loaded = { markets: true, tickers: true, balance: true, orders: true, positions: true };
  const store = new FrameStore();
  store.ingest(frame(fixtures.ready), { snapshot: true });
  store.apply(nativeFixture({ loaded, positions: [], positionsCompleteExcept: ['NEW-PERP'] }));
  expect(store.loaded).toEqual(loaded);
  expect(store.positionsCompleteExcept).toEqual(['NEW-PERP']);
  store.apply(nativeFixture({ loaded }));
  expect(store.positionsCompleteExcept).toBeUndefined();
  store.apply(nativeFixture({ loaded: { ...loaded, positionsComplete: true }, positionsCompleteExcept: ['NEW-PERP'] }));
  expect(store.positionsCompleteExcept).toBeUndefined();
  store.apply(nativeFixture({ loaded: { ...loaded, positions: false }, positionsCompleteExcept: ['NEW-PERP'] }));
  expect(store.positionsCompleteExcept).toBeUndefined();
});

it('drops the missing symbols when a table arrives without the STATUS that proves it', () => {
  const loaded = { markets: true, tickers: true, balance: true, orders: true, positions: true };
  const store = new FrameStore();
  store.ingest(frame(fixtures.ready), { snapshot: true });
  store.apply(nativeFixture({ loaded, positions: [], positionsCompleteExcept: ['NEW-PERP'] }));
  expect(store.positionsCompleteExcept).toEqual(['NEW-PERP']);
  store.apply(nativeFixture({ positions: [] }));
  expect(store.loaded.positions).toBe(true);
  expect(store.positionsCompleteExcept).toBeUndefined();
});

it('drops the missing symbols when the market identity is lost', () => {
  const loaded = { markets: true, tickers: true, balance: true, orders: true, positions: true };
  const store = new FrameStore();
  store.ingest(frame(fixtures.ready), { snapshot: true });
  store.apply(nativeFixture({ loaded, positions: [], positionsCompleteExcept: ['NEW-PERP'] }));
  expect(store.positionsCompleteExcept).toEqual(['NEW-PERP']);
  store.invalidateMarketIdentity();
  expect(store.positionsCompleteExcept).toBeUndefined();
});

it('proves the same positions as the Rust reader from the same frames', () => {
  const store = new FrameStore();
  for (const { step, snapshot, frame: bytes, positionsComplete, positionsCompleteExcept } of positionProof) {
    store.ingest(frame(bytes), { snapshot });
    expect(store.loaded.positionsComplete ?? false, step).toBe(positionsComplete);
    expect(store.positionsCompleteExcept ?? [], step).toEqual(positionsCompleteExcept);
  }
});

describe('native position notional', () => {
  const positionFrame = (notional: number | null) =>
    nativeFixture({
      positions: [
        {
          id: 'BTCUSDT',
          symbol: 'BTCUSDT',
          side: PositionSide.Long,
          entryPrice: 100,
          notional,
          leverage: 1,
          unrealizedPnl: 0,
          contracts: 1,
          liquidationPrice: null,
        },
      ],
    });

  it.each([null, 0, 1234.5])('decodes nullable native position notional %s exactly', (notional) => {
    const store = new FrameStore();
    store.apply(positionFrame(notional));
    expect(store.positions[0].notional).toBe(notional);
  });

  it.each([Infinity, -Infinity])('refuses nonfinite native position notional %s', (notional) => {
    const store = new FrameStore();
    expect(() => store.apply(positionFrame(notional))).toThrow(/invalid Position notional/);
    expect(store.positions).toEqual([]);
  });
});

describe('FrameStore native state', () => {
  it('retains unchanged section identities and versions across equal frames', () => {
    const store = new FrameStore();
    store.ingest(frame(fixtures.ready), { snapshot: true, seq: 10 });
    const before = store.data;
    const versions = store.versions;
    store.ingest(frame(fixtures.ready), { seq: 11 });
    expect(store.orders).toBe(before.orders);
    expect(store.positions).toBe(before.positions);
    expect(store.markets).toBe(before.markets);
    expect(store.tickers).toBe(before.tickers);
    expect(store.versions).toEqual(versions);
    expect(store.hasMarketIdentity).toBe(true);
    expect(store.hasAccountState).toBe(true);
    expect(store.latency).toBe(0);
  });

  it('publishes typed section changes with independent versions', () => {
    const store = new FrameStore();
    const values: Array<number | null> = [];
    const stop = store.subscribe('latency', (value, version) => {
      values.push(value);
      expect(version).toBe(store.version('latency'));
    });
    store.ingest(frame(fixtures.ready));
    const markets = store.markets;
    store.ingest(frame(fixtures.empty));
    expect(values).toEqual([0, null]);
    expect(store.markets).toBe(markets);
    stop();
    store.ingest(frame(fixtures.ready));
    expect(values).toEqual([0, null]);
  });

  it('rejects gaps until a fresh snapshot establishes a new sequence domain', () => {
    const store = new FrameStore();
    store.ingest(frame(fixtures.ready), { snapshot: true, seq: 1 });
    const before = store.data;
    expect(() => store.ingest(frame(fixtures.empty), { seq: 3 })).toThrow('sequence gap');
    expect(store.data).toBe(before);
    expect(store.snapshotRequired).toBe(true);
    expect(store.hasMarketIdentity).toBe(false);
    expect(() => store.ingest(frame(fixtures.empty), { seq: 2 })).toThrow('sequence gap');
    store.ingest(frame(fixtures.ready), { snapshot: true, seq: 20 });
    expect(store.snapshotRequired).toBe(false);
    expect(store.hasMarketIdentity).toBe(true);
    expect(store.seq).toBe(20);
  });

  it('keeps valid peers when SETTINGS fails and distinguishes subscriber failures', () => {
    const store = new FrameStore();
    store.ingest(frame(fixtures.ready));
    const leverage = store.fetchedLeverage;
    const malformed = frame(fixtures.ready);
    const settings = malformed.settings();
    if (!settings?.buyLeverage) throw new Error('Fixture missing rails');
    settings.buyLeverage[0] = NaN;
    expect(() => store.ingest(malformed)).toThrow('Invalid native Store leverage rails');
    expect(store.fetchedLeverage).toBe(leverage);
    expect(store.hasAccountState).toBe(true);
    const observed: boolean[] = [];
    store.subscribe(() => {
      throw new Error('subscriber');
    });
    store.subscribe(() => {
      observed.push(true);
    });
    expect(() => store.ingest(frame(fixtures.empty))).toThrow('subscriber failed');
    expect(observed).toEqual([true]);
    expect(store.snapshotRequired).toBe(false);
  });
});

it('delivers reentrant section notifications in version order with immutable snapshots', () => {
  const store = new FrameStore();
  const seen: Array<[number, number]> = [];
  store.subscribe('balance', (balance) => {
    if (balance.total === 1) store.ingest(nativeFixture({ balance: { ...balance, total: 2 } }));
  });
  store.subscribe('balance', (balance, version) => seen.push([balance.total, version]));
  store.ingest(nativeFixture({ balance: { used: 0, free: 0, total: 1, upnl: 0 } }));
  expect(seen).toEqual([
    [1, 1],
    [2, 2],
  ]);
});

it('applies independent derived sections when one native section is malformed', () => {
  const store = new FrameStore();
  const bytes = nativeStoreFrame({
    socketHealth: { publicHealthy: true, privateHealthy: false, publicInitialized: true, privateInitialized: false },
    ordersRisk: {},
    displayedMargin: { longExposure: null, shortExposure: 5, totalNotional: null },
  });
  const view = new DataView(bytes);
  for (let at = 16; at < bytes.byteLength; at += 8 + view.getUint32(at + 4, true)) {
    if (view.getUint16(at, true) === 29) view.setUint8(at + 12, 255);
  }
  expect(() => store.ingest(new Frame(bytes))).toThrow('invalid native store tag');
  expect(store.socketHealth?.publicHealthy).toBe(true);
  expect(store.displayedMargin).toEqual({ longExposure: null, shortExposure: 5, totalNotional: null });
});

it('retains only confirmed native settings after closing positions and clears them on reset', () => {
  const store = new FrameStore();
  store.ingest(
    nativeFixture({
      positions: [
        {
          id: 'native-id',
          symbol: 'BTC',
          side: PositionSide.Long,
          contracts: 2,
          entryPrice: 10,
          notional: 20,
          leverage: 3,
          unrealizedPnl: 1,
          liquidationPrice: null,
        },
      ],
    }),
  );
  store.ingest(nativeFixture({ positions: [] }));
  expect(store.positionSettings['native-id']).toEqual({
    id: 'native-id',
    symbol: 'BTC',
    side: PositionSide.Long,
    leverage: 3,
  });
  expect(store.positions).toEqual([]);
  store.reset();
  expect(store.positionSettings).toEqual({});
});

it('refuses readiness from the exact 40-byte STATUS-only snapshot, including after recovery', () => {
  const bytes = new ArrayBuffer(40);
  const view = new DataView(bytes);
  view.setUint32(0, 0x46584353, true);
  view.setUint16(4, 1, true);
  view.setUint16(6, 1, true);
  view.setUint16(16, 10, true);
  view.setUint32(20, 16, true);
  view.setUint32(24, 63, true);
  const store = new FrameStore();
  for (const recovered of [false, true]) {
    if (recovered) store.ingest(frame(fixtures.ready), { snapshot: true });
    store.ingest(new Frame(bytes), { snapshot: true });
    expect(store.hasMarketIdentity).toBe(false);
    expect(store.hasTickerState).toBe(false);
    expect(store.hasAccountState).toBe(false);
    expect(store.loaded).toEqual({
      markets: false,
      tickers: false,
      balance: false,
      orders: false,
      positions: false,
    });
  }
});

it('positions loaded without a completeness bit cannot prove flat, and status revokes proof', () => {
  const store = new FrameStore();
  store.apply(frame(fixtures.ready));
  expect(store.loaded.positions).toBe(true);
  expect(store.loaded.positionsComplete).toBeUndefined();
  const loaded = { ...store.loaded, positionsComplete: true };
  store.apply(nativeFixture({ loaded }));
  expect(store.loaded.positionsComplete).toBe(true);
  store.apply(nativeFixture({ loaded: { ...loaded, positionsComplete: false } }));
  expect(store.loaded.positions).toBe(true);
  expect(store.loaded.positionsComplete).toBeUndefined();
});

it('a sequence gap revokes published completeness until a recovery snapshot', () => {
  const store = new FrameStore();
  store.ingest(frame(fixtures.ready), { snapshot: true, seq: 1 });
  store.ingest(nativeFixture({ loaded: { ...store.loaded, positionsComplete: true } }), { seq: 2 });
  expect(store.loaded.positionsComplete).toBe(true);
  expect(() => store.ingest(frame(fixtures.empty), { seq: 4 })).toThrow('sequence gap');
  expect(store.loaded.positionsComplete).toBeUndefined();
  expect(store.loaded.positions).toBe(true);
});

it('a malformed source frame revokes published proof before recovery', () => {
  const store = new FrameStore();
  store.ingest(frame(fixtures.ready), { snapshot: true });
  store.apply(nativeFixture({ loaded: { ...store.loaded, positionsComplete: true } }));
  expect(store.loaded.positionsComplete).toBe(true);
  const positions = store.positions;
  expect(() => new Frame(new ArrayBuffer(1))).toThrow();
  store.invalidateMarketIdentity();
  expect(store.loaded.positionsComplete).toBeUndefined();
  expect(store.positions).toBe(positions);
  expect(() => store.apply(nativeFixture({ loaded: { ...store.loaded, positionsComplete: true } }))).toThrow(
    'Market identity requires a snapshot',
  );
  expect(store.loaded.positionsComplete).toBeUndefined();
  store.ingest(frame(fixtures.ready), { snapshot: true });
  store.apply(nativeFixture({ loaded: { ...store.loaded, positionsComplete: true } }));
  expect(store.loaded.positionsComplete).toBe(true);
});

// Codex on #4068 at 435edbcd: a split route delivered a replacement POSITIONS table
// before its STATUS, so the table briefly showed the previous population's proof.
describe('a positions table and its completeness commit together', () => {
  const proven = () => {
    const store = new FrameStore();
    store.ingest(frame(fixtures.ready), { snapshot: true });
    store.apply(nativeFixture({ loaded: { ...store.loaded, positionsComplete: true } }));
    expect(store.loaded.positionsComplete).toBe(true);
    return store;
  };
  /** Proof after each message, and whether the replacement table was visible then. */
  const deliver = (store: FrameStore, messages: Array<Partial<StoreData>>) =>
    messages.map((data) => {
      store.apply(nativeFixture(data));
      return [data.positions !== undefined, store.loaded.positionsComplete === true] as const;
    });
  const replaced = (steps: ReadonlyArray<readonly [boolean, boolean]>) =>
    steps.filter((_, index) => steps.slice(0, index + 1).some(([table]) => table)).map(([, proof]) => proof);

  // Each split route's messages, in order: the table, then display/public data, then STATUS.
  const routes = (complete: boolean, store: FrameStore) => {
    const loaded = { ...store.loaded, positionsComplete: complete };
    return {
      'native size split': [{ positions: [] }, { balance: store.balance }, { loaded }],
      'hosted readiness barrier': [{ positions: [], balance: store.balance }, { balance: store.balance }, { loaded }],
      'senders keeping STATUS with POSITIONS': [{ balance: store.balance }, { positions: [], loaded }],
    } satisfies Record<string, Array<Partial<StoreData>>>;
  };

  it.each(Object.keys(routes(false, new FrameStore())))(
    'never shows an incomplete replacement table with true proof: %s',
    (route) => {
      const store = proven();
      const steps = deliver(store, routes(false, store)[route as keyof ReturnType<typeof routes>]);
      expect(replaced(steps).length).toBeGreaterThan(0);
      expect(replaced(steps)).toEqual(replaced(steps).map(() => false));
      expect(store.positions).toEqual([]);
    },
  );

  it.each(Object.keys(routes(true, new FrameStore())))('a healthy table update regains proof: %s', (route) => {
    const store = proven();
    const steps = deliver(store, routes(true, store)[route as keyof ReturnType<typeof routes>]);
    expect(steps.at(-1)).toEqual([expect.any(Boolean), true]);
  });

  it('keeps proof at every message when STATUS travels with its table', () => {
    const store = proven();
    const steps = deliver(store, routes(true, store)['senders keeping STATUS with POSITIONS']);
    expect(steps.map(([, proof]) => proof)).toEqual([true, true]);
  });
});

it('keeps order and position update counters monotonic through snapshot recovery and reset', () => {
  const store = new FrameStore();
  store.ingest(frame(fixtures.ready), { snapshot: true });
  const first = store.updateIds;
  store.ingest(frame(fixtures.ready), { snapshot: true });
  expect(store.updateIds).toEqual(first);
  store.reset();
  const reset = store.updateIds;
  expect(reset.orders).toBeGreaterThanOrEqual(first.orders);
  expect(reset.positions).toBeGreaterThanOrEqual(first.positions);
  store.ingest(frame(fixtures.ready), { snapshot: true });
  expect(store.updateIds.orders).toBeGreaterThanOrEqual(reset.orders);
  expect(store.updateIds.positions).toBeGreaterThanOrEqual(reset.positions);
});

it('retains native closed-position settings through same-account snapshot recovery', () => {
  const store = new FrameStore();
  store.ingest(
    nativeFixture({
      positions: [
        {
          id: 'closed-native',
          symbol: 'BTC',
          side: PositionSide.Long,
          contracts: 2,
          entryPrice: 100,
          notional: 200,
          leverage: 10,
          unrealizedPnl: 7,
          liquidationPrice: null,
        },
      ],
    }),
  );
  store.ingest(nativeFixture({ positions: [] }), { snapshot: true });
  expect(store.positionSettings['closed-native']?.leverage).toBe(10);
  expect(store.positions).toEqual([]);
  store.ingest(nativeFixture({ fetchedLeverage: { BTC: { buyLeverage: 20, sellLeverage: 20 } } }, ['BTC']));
  expect(store.positionSettings['closed-native']?.leverage).toBe(20);
});

it('counts independent empty stream observations after equal account reads without replacing rows', () => {
  const store = new FrameStore();
  store.apply(nativeFixture({ orders: [] }));
  const orders = store.orders;
  const before = store.observationIds.orders;
  store.apply(new Frame(nativeStoreFrame({ orders: [] }, undefined, true)));
  expect(store.observationIds.orders).toBe(before);
  store.apply(nativeFixture({ orders: [] }));
  expect(store.observationIds.orders).toBe(before + 1);
  expect(store.updateIds.orders).toBe(0);
  expect(store.orders).toBe(orders);
});

it('keeps empty stream censuses out of UI update IDs and subscriptions', () => {
  const store = new FrameStore();
  let notifications = 0;
  let receipts = 0;
  store.subscribe(() => notifications++);
  store.subscribeAccountObservations(() => receipts++);
  const before = store.data;
  const versions = store.versions;
  store.apply(nativeFixture({ orders: [], positions: [] }));
  expect(store.updateIds).toEqual({ orders: 0, positions: 0 });
  expect(store.data).toBe(before);
  expect(store.versions).toEqual(versions);
  expect(notifications).toBe(0);
  expect(receipts).toBe(1);
  expect(store.observationIds).toEqual({ orders: 1, positions: 1 });
  store.apply(nativeFixture({ latency: 1 }));
  expect(receipts).toBe(1);
  expect(store.updateIds).toEqual({ orders: 0, positions: 0 });
});

// Rule 5 / #3640 review: account observer failures cannot suppress financial subscriptions.
it.each([false, true])('delivers accepted balances to UI peers when an account observer throws=%s', (throws) => {
  const store = new FrameStore();
  const ui: number[] = [];
  let peers = 0;
  store.subscribeAccountObservations(() => {
    if (throws) throw new Error('account observer failed');
  });
  store.subscribeAccountObservations(() => peers++);
  store.subscribe('balance', (balance) => ui.push(balance.total));
  const ingest = () => store.ingest(nativeFixture({ orders: [], balance: { used: 0, free: 1, total: 1, upnl: 0 } }));
  if (throws) expect(ingest).toThrow('observation subscriber failed');
  else ingest();
  expect(store.balance.total).toBe(1);
  expect(peers).toBe(1);
  expect(ui).toEqual([1]);
  expect(store.version('balance')).toBe(1);
  expect(store.updateIds.orders).toBe(0);
  expect(store.observationIds.orders).toBe(1);
  expect(store.snapshotRequired).toBe(false);
  expect(store.recovery.size).toBe(0);
});

it('preserves accepted UI snapshot order when a throwing account observer reenters', () => {
  const store = new FrameStore();
  const ui: number[] = [];
  store.subscribeAccountObservations(() => {
    if (store.balance.total === 1) store.ingest(nativeFixture({ balance: { used: 0, free: 2, total: 2, upnl: 0 } }));
    throw new Error('reentrant observer failed');
  });
  store.subscribe('balance', (balance) => ui.push(balance.total));
  expect(() => store.ingest(nativeFixture({ orders: [], balance: { used: 0, free: 1, total: 1, upnl: 0 } }))).toThrow(
    'observation subscriber failed',
  );
  expect(ui).toEqual([1, 2]);
  expect(store.balance.total).toBe(2);
});

// Covers (docs/plans/RUST_FRAME_FED_READ_COVER.md §4.2) let a caller wait for an orders
// read sent after its ask: they commit with the ORDERS beside them, on this realm's clock.
describe('orders read covers', () => {
  type Section = { kind: number; revision: number; payload: Uint8Array };
  const scxf = (time: number, sections: Section[]) => {
    const size = sections.reduce((total, section) => total + 8 + section.payload.length, 16);
    const bytes = new Uint8Array(size);
    const view = new DataView(bytes.buffer);
    view.setUint32(0, 0x46584353, true);
    view.setUint16(4, 1, true);
    view.setUint16(6, sections.length, true);
    view.setFloat64(8, time, true);
    let offset = 16;
    for (const section of sections) {
      view.setUint16(offset, section.kind, true);
      view.setUint16(offset + 2, section.revision, true);
      view.setUint32(offset + 4, section.payload.length, true);
      bytes.set(section.payload, offset + 8);
      offset += 8 + section.payload.length;
    }
    return new Frame(bytes.buffer);
  };
  const strings = (texts: string[]): Section => {
    const encoded = texts.map((text) => new TextEncoder().encode(text));
    const head = 4 + 4 * (texts.length + 1);
    const length = head + encoded.reduce((total, text) => total + text.length, 0);
    const payload = new Uint8Array(Math.ceil(length / 8) * 8);
    const view = new DataView(payload.buffer);
    view.setUint32(0, texts.length, true);
    let at = 0;
    encoded.forEach((text, i) => {
      view.setUint32(4 + 4 * i, at, true);
      payload.set(text, head + at);
      at += text.length;
    });
    view.setUint32(4 + 4 * texts.length, at, true);
    return { kind: 1, revision: 0, payload };
  };
  const noOrders: Section = { kind: 7, revision: 1, payload: new Uint8Array(8) };
  // ORDERS_READ revision 1, as `Store::write_orders_read` lays it out.
  const ordersRead = (account: number, symbols: [string, number][] = []): Section[] => {
    const coversAt = 16 + Math.ceil((symbols.length * 4) / 8) * 8;
    const payload = new Uint8Array(coversAt + symbols.length * 8);
    const view = new DataView(payload.buffer);
    view.setUint32(0, symbols.length, true);
    view.setFloat64(8, account, true);
    symbols.forEach(([, sent], i) => {
      view.setUint32(16 + 4 * i, i, true);
      view.setFloat64(coversAt + 8 * i, sent, true);
    });
    return [strings(symbols.map(([symbol]) => symbol)), { kind: 23, revision: 1, payload }];
  };
  const at = (now: number) => vi.spyOn(Date, 'now').mockReturnValue(now);
  afterEach(() => vi.restoreAllMocks());

  it('rejects a read sent before the ask even when transit projects it past the ask', () => {
    const store = new FrameStore();
    at(3_100);
    store.ingest(scxf(3_000, [noOrders, ...ordersRead(2_999)]), { snapshot: true });
    expect(store.ordersReadCover('BTCUSDT')).toBe(3_099);
    const requested = '01234567-89ab-4def-8123-456789abcdef-000000000002';
    expect(store.hasOrdersReadCover('BTCUSDT', requested)).toBe(false);

    const token = '01234567-89ab-4def-8123-456789abcdef-000000000003';
    const payload = new Uint8Array(16);
    const view = new DataView(payload.buffer);
    view.setUint32(8, 1, true);
    view.setUint32(12, 1, true);
    const cover = { kind: 36, revision: 0, payload };
    store.ingest(scxf(3_101, [noOrders, strings([token, 'BTCUSDT']), cover]));
    expect(store.ordersReadToken('BTCUSDT')).toBe(token);
    expect(store.hasOrdersReadCover('BTCUSDT', token)).toBe(true);
    expect(store.hasOrdersReadCover('BTCUSDT', requested)).toBe(false);
    expect(store.hasOrdersReadCover('ETHUSDT', token)).toBe(false);
    expect(store.hasOrdersReadCover('', token)).toBe(false);
    expect(store.hasOrdersReadCover('BTCUSDT', requested.replace(/^0/, '1'))).toBe(false);

    // A later stream publication keeps the time cover while withdrawing causal evidence.
    store.ingest(scxf(3_102, [noOrders, ...ordersRead(3_100)]));
    expect(store.ordersReadCover('BTCUSDT')).toBeDefined();
    expect(store.hasOrdersReadCover('BTCUSDT', token)).toBe(false);
  });

  it('recognizes two covers for the same symbol from different page namespaces', () => {
    const store = new FrameStore();
    const first = '01234567-89ab-4def-8123-456789abcdef-000000000001';
    const second = '11234567-89ab-4def-8123-456789abcdef-000000000001';
    const tokenCover = (ref: number) => {
      const payload = new Uint8Array(16);
      const view = new DataView(payload.buffer);
      view.setUint32(0, ref, true);
      view.setUint32(8, 1, true);
      view.setUint32(12, 2, true);
      return { kind: 36, revision: 0, payload };
    };
    const frame = scxf(3_000, [noOrders, strings([first, second, 'BTCUSDT']), tokenCover(1), tokenCover(0)]);
    expect(frame.ordersReadTokens()).toHaveLength(2);
    store.ingest(frame, { snapshot: true });
    expect(store.hasOrdersReadCover('BTCUSDT', first)).toBe(true);
    expect(store.hasOrdersReadCover('BTCUSDT', second)).toBe(true);

    expect(() => store.ingest(frame, { seq: -1 })).toThrow('Invalid frame sequence');
    expect(store.hasOrdersReadCover('BTCUSDT', first)).toBe(false);
    store.apply(frame, true, true);
    expect(store.hasOrdersReadCover('BTCUSDT', first)).toBe(true);

    let observedProof: boolean | undefined;
    const unsubscribe = store.subscribeAccountObservations(() => {
      observedProof = store.hasOrdersReadCover('BTCUSDT', first);
      throw new Error('observer rejected frame');
    });
    expect(() => store.ingest(frame)).toThrow('observation subscriber failed');
    unsubscribe();
    expect(observedProof).toBe(false);
    expect(store.hasOrdersReadCover('BTCUSDT', first)).toBe(true);

    store.invalidateOrdersReadProof();
    store.ingest(frame);
    expect(store.hasOrdersReadCover('BTCUSDT', first)).toBe(false);
    store.ingest(frame, { snapshot: true });
    expect(store.hasOrdersReadCover('BTCUSDT', first)).toBe(true);

    const invalidMarker = { kind: 21, revision: 0, payload: new Uint8Array(8) };
    const rejected = scxf(3_001, [noOrders, strings([first, second, 'BTCUSDT']), tokenCover(0), invalidMarker]);
    const fresh = new FrameStore();
    const previous = fresh.orders;
    expect(() => fresh.ingest(rejected)).toThrow('Invalid account read marker');
    expect(fresh.orders).toBe(previous);
    expect(fresh.hasOrdersReadCover('BTCUSDT', first)).toBe(false);

    const validMarker = { kind: 21, revision: 0, payload: new Uint8Array(0) };
    const duplicateMarker = scxf(3_001, [
      noOrders,
      strings([first, second, 'BTCUSDT']),
      tokenCover(0),
      validMarker,
      invalidMarker,
    ]);
    expect(() => fresh.ingest(duplicateMarker)).toThrow('Invalid account read marker');
    expect(fresh.orders).toBe(previous);
    expect(fresh.hasOrdersReadCover('BTCUSDT', first)).toBe(false);

    const duplicate = scxf(3_001, [noOrders, noOrders, strings([first, second, 'BTCUSDT']), tokenCover(0)]);
    store.ingest(duplicate);
    expect(store.hasOrdersReadCover('BTCUSDT', first)).toBe(false);

    const accountCover = tokenCover(0);
    new DataView(accountCover.payload.buffer).setUint32(4, 1, true);
    const mixedScope = scxf(3_002, [noOrders, strings([first, second, 'BTCUSDT']), accountCover]);
    expect(mixedScope.ordersReadTokens()).toEqual([]);
    new DataView(accountCover.payload.buffer).setUint32(8, 0, true);
    const conflict = scxf(3_002, [noOrders, strings([first, second, 'BTCUSDT']), tokenCover(0), accountCover]);
    store.ingest(conflict);
    expect(store.hasOrdersReadCover('', first)).toBe(false);
    expect(store.hasOrdersReadCover('BTCUSDT', first)).toBe(false);
  });

  it('converts source send times to this realm and takes a symbol’s newer cover', () => {
    const store = new FrameStore();
    expect(store.ordersReadCover('BTCUSDT')).toBeUndefined();
    // The source clock reads 10 000 when this realm reads 1 000 000.
    at(1_000_000);
    const read = ordersRead(5_000, [
      ['BTCUSDT', 9_000],
      ['SOLUSDT', 4_000],
    ]);
    store.ingest(scxf(10_000, [noOrders, ...read]), { snapshot: true });
    expect(store.ordersReadCover('BTCUSDT')).toBe(999_000);
    expect(store.ordersReadCover('SOLUSDT')).toBe(995_000);
    expect(store.ordersReadCover('ETHUSDT')).toBe(995_000);
    expect(store.ordersReadCover('')).toBe(995_000);
  });

  it('takes the clock offset from the fastest recent frame', () => {
    const store = new FrameStore();
    at(1_000_500);
    store.ingest(scxf(10_000, [noOrders, ...ordersRead(5_000)]), { snapshot: true });
    expect(store.ordersReadCover('BTCUSDT')).toBe(995_500);
    at(1_001_000);
    store.ingest(scxf(11_000, []));
    expect(store.ordersReadCover('BTCUSDT')).toBe(995_000);
    at(1_002_900);
    store.ingest(scxf(12_000, []));
    expect(store.ordersReadCover('BTCUSDT')).toBe(995_000);
  });

  it('proves nothing account-wide from per-symbol reads alone', () => {
    const store = new FrameStore();
    at(10_000);
    store.ingest(scxf(10_000, [noOrders, ...ordersRead(Number.NaN, [['ETHUSDT', 7_000]])]), { snapshot: true });
    expect(store.ordersReadCover('ETHUSDT')).toBe(7_000);
    expect(store.ordersReadCover('BTCUSDT')).toBeUndefined();
    expect(store.ordersReadCover('')).toBeUndefined();
  });

  it('keeps covers until ORDERS arrive without them, and clears them on snapshots and reset', () => {
    const store = new FrameStore();
    at(10_000);
    store.ingest(scxf(10_000, [noOrders, ...ordersRead(5_000)]), { snapshot: true });
    store.ingest(scxf(10_000, []));
    expect(store.ordersReadCover('BTCUSDT')).toBe(5_000);
    store.ingest(scxf(10_000, [noOrders]));
    expect(store.ordersReadCover('BTCUSDT')).toBeUndefined();

    store.ingest(scxf(10_000, [noOrders, ...ordersRead(6_000)]));
    expect(store.ordersReadCover('BTCUSDT')).toBe(6_000);
    store.ingest(scxf(10_000, []), { snapshot: true });
    expect(store.ordersReadCover('BTCUSDT')).toBeUndefined();

    store.ingest(scxf(10_000, [noOrders, ...ordersRead(7_000)]));
    store.reset();
    expect(store.ordersReadCover('BTCUSDT')).toBeUndefined();
    // A fresh stamp after reset must not revive the old cover beside empty orders.
    store.ingest(scxf(10_000, []));
    expect(store.orders).toEqual([]);
    expect(store.ordersReadCover('BTCUSDT')).toBeUndefined();
  });

  it('forgets the old source clock on reset', () => {
    const store = new FrameStore();
    at(10_000);
    store.ingest(scxf(10_000, [noOrders, ...ordersRead(7_000)]), { snapshot: true });
    store.reset();
    // Covers from an unstamped frame cannot borrow the previous source's offset.
    store.ingest(scxf(0, [noOrders, ...ordersRead(8_000)]), { snapshot: true });
    expect(store.ordersReadCover('BTCUSDT')).toBeUndefined();
  });

  it('never adopts covers beside ORDERS that failed to decode', () => {
    const store = new FrameStore();
    at(10_000);
    store.ingest(scxf(10_000, [noOrders, ...ordersRead(5_000)]), { snapshot: true });
    const truncated = new Uint8Array(8);
    new DataView(truncated.buffer).setUint32(0, 5, true);
    const bad = scxf(10_000, [{ kind: 7, revision: 1, payload: truncated }, ...ordersRead(8_000)]);
    expect(() => store.ingest(bad)).toThrow(FrameApplyError);
    expect(store.ordersReadCover('BTCUSDT')).toBe(5_000);
  });

  it('reports no cover until a frame stamp has measured the source clock', () => {
    const store = new FrameStore();
    store.ingest(scxf(0, [noOrders, ...ordersRead(5_000)]), { snapshot: true });
    expect(store.ordersReadCover('BTCUSDT')).toBeUndefined();
  });
});

import type { Ticker } from '../generated/Ticker';

import { describe, expect, it, vi } from 'vitest';

import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { nativeFixture } from '../__tests__/cutover/nativeFixture';
import { getTickerPredictedBestAsk } from '../utils/getTickerPredictedBestAsk';
import { FrameStore } from './frameStore';
import { readTickerDeltaFrame, readTickerFrame, readTickerObservationFrame } from './tickerFrames';

const observationFrame = (times: number[], row = 0) => {
  const bytes = new ArrayBuffer(56);
  const view = new DataView(bytes);
  new Uint8Array(bytes, 0, 4).set([83, 67, 88, 70]);
  view.setUint16(4, 1, true);
  view.setUint16(6, 1, true);
  view.setFloat64(8, 99_000, true);
  view.setUint16(16, 24, true);
  view.setUint32(20, 32, true);
  [row, ...times].forEach((value, slot) => view.setFloat64(24 + slot * 8, value, true));
  return new Frame(bytes);
};

const ticker: Ticker = {
  id: 'BTC',
  symbol: 'BTC-PERP',
  bid: 0,
  ask: 0,
  last: 3,
  mark: 4,
  index: 0,
  percentage: 0,
  openInterest: 0,
  fundingRate: 0,
  fundingTime: 0,
  volume: 0,
  quoteVolume: 0,
};

it('a price seen again unchanged is for the engine alone: the store keeps its state and wakes nobody', () => {
  const store = new FrameStore();
  store.apply(
    nativeFixture(
      { tickers: [ticker] },
      store.markets.map((row) => row.symbol),
    ),
  );
  const { data, versions } = store;
  const listener = vi.fn();
  store.subscribe(listener);
  // TICKER_REFERENCES (39): [symbol ref, pad, last/mark/index ages].
  const { buffer } = observationFrame([0, 0, 0]);
  new DataView(buffer).setUint16(16, 39, true);
  store.apply(new Frame(buffer));
  expect(store.data).toBe(data);
  expect(store.versions).toEqual(versions);
  expect(store.snapshotRequired).toBe(false);
  expect(listener).not.toHaveBeenCalled();
});

it('observation-only packed frames keep independent source times through store serialization and worker objects', () => {
  const store = new FrameStore();
  store.apply(
    nativeFixture(
      { tickers: [ticker] },
      store.markets.map((row) => row.symbol),
    ),
  );
  const frame = observationFrame([0, -Infinity, 12.5]);
  store.apply(frame);
  expect(store.tickers[0].observedAt).toEqual([0, null, 12.5]);
  const worker = new FrameStore();
  worker.apply(
    nativeFixture(
      structuredClone(store.data),
      worker.markets.map((row) => row.symbol),
    ),
  );
  expect(worker.tickers[0].observedAt).toEqual([0, null, 12.5]);
  expect(worker.tickers[0].last).toBe(3);
  expect(getTickerPredictedBestAsk(worker.tickers[0])).toBe(3);
  store.apply(
    nativeFixture(
      { tickers: [{ ...store.tickers[0] }] },
      store.markets.map((row) => row.symbol),
    ),
  );
  expect(store.tickers[0].observedAt).toEqual([0, null, 12.5]);
});

it('a missing observation section preserves provenance and an invalid row refuses', () => {
  const store = new FrameStore();
  store.apply(
    nativeFixture(
      { tickers: [{ ...ticker, observedAt: [1, null, 3] }] },
      store.markets.map((row) => row.symbol),
    ),
  );
  const bytes = new ArrayBuffer(16);
  new Uint8Array(bytes, 0, 4).set([83, 67, 88, 70]);
  new DataView(bytes).setUint16(4, 1, true);
  const empty = new Frame(bytes);
  expect(readTickerFrame(empty.tickers(), () => undefined)).toBeUndefined();
  expect(readTickerDeltaFrame(empty, 1)).toBeUndefined();
  expect(readTickerObservationFrame(empty, store.tickers)).toBeUndefined();
  expect(() => readTickerObservationFrame(observationFrame([1, 2, 3], 1), store.tickers)).toThrow(
    'Invalid ticker observation row',
  );
  expect(store.tickers[0].observedAt).toEqual([1, null, 3]);
});

it('native snapshots and midpoint clears decode into the generated contract without restamping observations', async () => {
  const { execFileSync } = await import('node:child_process');
  const { resolve } = await import('node:path');
  const manifest = resolve(__dirname, '../../../../sdk-rs/Cargo.toml');
  const frames: number[][] = JSON.parse(
    execFileSync(
      'cargo',
      [
        'run',
        '--locked',
        '--manifest-path',
        manifest,
        '-p',
        'safe-cex-engine',
        '--example',
        'ticker_contract_frames',
        '-j2',
        '--quiet',
      ],
      { encoding: 'utf8', timeout: 120_000 },
    ),
  );
  const store = new FrameStore();
  const apply = (bytes: number[]) => {
    const frame = new Frame(Uint8Array.from(bytes).buffer);
    store.apply(frame);
  };
  const table = new Frame(Uint8Array.from(frames[0]).buffer).tickers();
  if (!table) throw new Error('Native fixture is missing its ticker table');
  expect(() => readTickerFrame({ ...table, identity: undefined }, () => undefined)).toThrow(
    'Missing native ticker identity',
  );
  expect(readTickerDeltaFrame(new Frame(Uint8Array.from(frames[1]).buffer), 2, true)).toBeUndefined();
  apply(frames[0]);
  expect(store.tickers[0]).toMatchObject({
    bid: 0,
    ask: 2,
    last: 3,
    mark: 4,
    index: 5,
    midPrice: 0,
    observedAt: [0, null, 12.5],
  });
  expect(store.tickers[1]).toMatchObject({ id: 'native-orphan-id', symbol: 'DELISTED', last: 6 });
  const identity = store.tickers[0];
  apply(frames[1]);
  expect(store.tickers[0]).not.toBe(identity);
  expect(store.tickers[0]).not.toHaveProperty('midPrice');
  expect(store.tickers[0].observedAt).toEqual([0, null, 12.5]);
  apply(frames[2]);
  expect(store.tickers[0]).not.toHaveProperty('midPrice');
  expect(store.tickers[0].observedAt).toEqual([0, null, 12.5]);
  const worker = new FrameStore();
  worker.apply(
    nativeFixture(
      structuredClone(store.data),
      worker.markets.map((row) => row.symbol),
    ),
  );
  expect(worker.tickers[0]).toEqual(store.tickers[0]);
  expect(getTickerPredictedBestAsk(worker.tickers[0])).toBe(2);
}, 120_000);

it('deltas and observations in one frame copy each row once and never touch published rows', () => {
  const store = new FrameStore();
  const rows = [
    ticker,
    { ...ticker, id: 'ETH', symbol: 'ETH-PERP', midPrice: 7 },
    { ...ticker, id: 'SOL', symbol: 'SOL-PERP' },
  ];
  store.apply(
    nativeFixture(
      { tickers: rows },
      store.markets.map((row) => row.symbol),
    ),
  );
  const published = store.tickers;
  const before = structuredClone(published);
  // TICKER_DELTAS rev 1: row 0 sets bid and ask; row 1 clears its midpoint (bit 11, NaN).
  const deltas = [0, 0b11, 10, 11, 1, 1 << 11, NaN];
  // TICKER_OBSERVATIONS: row 0 (patched above) and row 1 (cleared above) and nothing for row 2.
  const observations = [0, 5, -Infinity, 6, 1, 8, 9, -Infinity];
  const bytes = new ArrayBuffer(16 + 8 + deltas.length * 8 + 8 + observations.length * 8);
  const view = new DataView(bytes);
  new Uint8Array(bytes, 0, 4).set([83, 67, 88, 70]);
  view.setUint16(4, 1, true);
  view.setUint16(6, 2, true);
  let at = 16;
  for (const [kind, revision, values] of [
    [4, 1, deltas],
    [24, 0, observations],
  ] as const) {
    view.setUint16(at, kind, true);
    view.setUint16(at + 2, revision, true);
    view.setUint32(at + 4, values.length * 8, true);
    values.forEach((value, slot) => view.setFloat64(at + 8 + slot * 8, value, true));
    at += 8 + values.length * 8;
  }
  store.apply(new Frame(bytes));
  expect(store.tickers[0]).toEqual({ ...ticker, bid: 10, ask: 11, observedAt: [5, null, 6] });
  expect(store.tickers[1]).toEqual({ ...ticker, id: 'ETH', symbol: 'ETH-PERP', observedAt: [8, 9, null] });
  expect(store.tickers[1]).not.toHaveProperty('midPrice');
  expect(store.tickers[2]).toBe(published[2]);
  expect(store.tickersBySymbol['BTC-PERP']).toBe(store.tickers[0]);
  expect(store.tickersById.ETH).toBe(store.tickers[1]);
  expect(published).toEqual(before);
});

const receiptFrame = (...words: number[]) => {
  const bytes = new ArrayBuffer(24 + words.length * 4);
  const view = new DataView(bytes);
  new Uint8Array(bytes, 0, 4).set([83, 67, 88, 70]);
  view.setUint16(4, 1, true);
  view.setUint16(6, 1, true);
  view.setFloat64(8, 99_000, true);
  view.setUint16(16, 38, true);
  view.setUint32(20, words.length * 4, true);
  words.forEach((value, slot) => view.setUint32(24 + slot * 4, value, true));
  return new Frame(bytes);
};

describe('ticker receipts', () => {
  const loaded = () => {
    const store = new FrameStore();
    store.apply(nativeFixture({ tickers: [ticker] }, []));
    return store;
  };

  it('reports equal deliveries to their own subscribers and wakes nobody else', () => {
    const store = loaded();
    const ui = vi.fn();
    const heard = vi.fn();
    store.subscribe(ui);
    const stop = store.subscribeTickerReceipts(heard);
    const before = store.data;
    store.apply(receiptFrame(0, 3));
    store.apply(receiptFrame(0, 0));
    const receipt = { symbol: 'BTC-PERP', last: 3 };
    expect(heard.mock.calls).toEqual([
      [[{ ...receipt, lastIsTrade: true, lastReported: true }]],
      [[{ ...receipt, lastIsTrade: false, lastReported: false }]],
    ]);
    expect(store.data).toBe(before);
    expect(ui).not.toHaveBeenCalled();
    stop();
    store.apply(receiptFrame(0, 3));
    expect(heard).toHaveBeenCalledTimes(2);
  });

  it('refuses a row the table lacks, and one failing subscriber does not silence another', () => {
    const store = loaded();
    const heard = vi.fn();
    store.subscribeTickerReceipts(() => {
      throw new Error('broken');
    });
    store.subscribeTickerReceipts(heard);
    expect(() => store.apply(receiptFrame(5, 3))).toThrow('Invalid ticker receipt row');
    expect(heard).not.toHaveBeenCalled();
    expect(() => store.apply(receiptFrame(0, 3))).toThrow('ticker receipt subscriber failed');
    expect(heard).toHaveBeenCalledOnce();
  });

  it('delivers no receipt from a frame whose ticker update was refused', () => {
    const store = loaded();
    const heard = vi.fn();
    store.subscribeTickerReceipts(heard);
    const receipts = receiptFrame(0, 3);
    // Each section fails after the frame decoded, so the receipt beside it reads a stale row.
    for (const broken of ['tickers', 'tickerDeltas', 'tickerObservations', 'optionTickers'] as const) {
      const frame = receiptFrame(0, 3);
      vi.spyOn(frame, broken).mockImplementation(() => {
        throw new Error(`bad ${broken}`);
      });
      expect(() => store.apply(frame)).toThrow(`bad ${broken}`);
    }
    expect(heard).not.toHaveBeenCalled();
    store.apply(receipts);
    expect(heard).toHaveBeenCalledOnce();
  });

  it('still delivers a receipt beside a refused section that is not about tickers', () => {
    const store = loaded();
    const heard = vi.fn();
    store.subscribeTickerReceipts(heard);
    const frame = receiptFrame(0, 3);
    vi.spyOn(frame, 'balance').mockImplementation(() => {
      throw new Error('bad balance');
    });
    expect(() => store.apply(frame)).toThrow('bad balance');
    expect(heard).toHaveBeenCalledOnce();
  });
});

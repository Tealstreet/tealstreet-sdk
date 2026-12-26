// @vitest-environment node
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { consumerFrame } from '@tealstreet/safe-cex/src/__tests__/cutover/consumerFrame';
import { createMockMarket } from './testMarket.fixture';
import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { FrameStore } from '@tealstreet/safe-cex/src/store/frameStore';
import { acceptFrameAccountSnapshot, configureFrameClient, decodeHostedFrameData, processFrame, registerFrameAccount, resetAllFrameState, requestFrameAccountSnapshot, setHostedFrameBase64Decoder } from './hostedFrameClient';

const requestSnapshot = vi.fn(() => true);
beforeEach(() => { requestSnapshot.mockReset().mockReturnValue(true); configureFrameClient({ requestSnapshot }); });
afterEach(() => { resetAllFrameState(); vi.restoreAllMocks(); vi.useRealTimers(); });
let n = 0;
const account = () => { const name = `acct-${++n}`; registerFrameAccount(name, 'bybit', {}); return name; };
const frame = (acct: string, msg: Record<string, unknown>) => processFrame({ ...msg }, acct, 'inst-1')[0] ?? null;
describe('orderbook reconstruction', () => {
  const snapshot = (acct: string) =>
    frame(acct, {
      op: 'listenOrderBook',
      data: {
        symbol: 'BTCUSDT',
        subId: 'sub-1',
        orderbook: {
          bids: [
            { price: 100, amount: 1 },
            { price: 99, amount: 2 },
          ],
          asks: [{ price: 101, amount: 3 }],
        },
      },
    });

  it('asks for a snapshot and drops the delta when there is no baseline', () => {
    const acct = account();

    expect(frame(acct, { op: 'listenOrderBook:delta', data: { symbol: 'BTCUSDT', bids: [[100, 1]] } })).toBeNull();
    // Nothing else schedules a full book, so without this the feed stays dead.
    expect(requestSnapshot).toHaveBeenCalledWith(acct);
  });

  it('rewrites a delta as a full book: sorted, cumulative, zero removes a level', () => {
    const acct = account();
    snapshot(acct);

    const out = frame(acct, {
      op: 'listenOrderBook:delta',
      data: {
        symbol: 'BTCUSDT',
        subId: 'sub-1',
        bids: [
          [99, 0],
          [98, 5],
        ],
        asks: [[101, 4]],
      },
    });

    // Downstream only ever sees `listenOrderBook`, never the delta op.
    expect(out?.op).toBe('listenOrderBook');
    expect(out?.data).toEqual({
      symbol: 'BTCUSDT',
      subId: 'sub-1',
      orderbook: {
        bids: [
          { price: 100, amount: 1, total: 1 },
          { price: 98, amount: 5, total: 6 },
        ],
        asks: [{ price: 101, amount: 4, total: 4 }],
      },
    });
    expect(requestSnapshot).not.toHaveBeenCalled();
  });

  it('keeps a per-symbol baseline', () => {
    const acct = account();
    snapshot(acct);

    expect(frame(acct, { op: 'listenOrderBook:delta', data: { symbol: 'ETHUSDT', bids: [[1, 1]] } })).toBeNull();
    expect(requestSnapshot).toHaveBeenCalledWith(acct);
  });

  it('drops the baseline on reconnect', () => {
    const acct = account();
    snapshot(acct);
    resetAllFrameState();

    expect(frame(acct, { op: 'listenOrderBook:delta', data: { symbol: 'BTCUSDT', bids: [[100, 1]] } })).toBeNull();
  });
});


const source = (seq: number, snapshot = false) => {
  const bytes = consumerFrame({ markets: [createMockMarket()] });
  return { op: 'frame', seq, snapshot, data: btoa(String.fromCharCode(...new Uint8Array(bytes))) };
};


it('retains the recovery deadline across envelope-valid snapshots rejected by native sections', () => {
  vi.useFakeTimers();
  vi.setSystemTime(1_000);
  const acct = account();
  const store = new FrameStore();
  // Reviewer's valid envelope / invalid TICKERS table: one row, no columns.
  const broken = new ArrayBuffer(32);
  const view = new DataView(broken);
  view.setUint32(0, 0x46584353, true);
  view.setUint16(4, 1, true);
  view.setUint16(6, 1, true);
  view.setUint16(16, 3, true);
  view.setUint32(20, 8, true);
  view.setUint32(24, 1, true);
  expect(() => new Frame(broken)).not.toThrow();
  const data = btoa(String.fromCharCode(...new Uint8Array(broken)));
  for (let i = 0; i < 5; i++) {
    const output = frame(acct, { op: 'frame', seq: i + 1, snapshot: true, data });
    if (!(output?.data instanceof ArrayBuffer)) throw new Error('Expected the source envelope to pass');
    const buffer = output.data;
    expect(() => store.ingest(new Frame(buffer), { snapshot: true })).toThrow();
    requestFrameAccountSnapshot(acct, true, true);
    vi.advanceTimersByTime(0);
    vi.advanceTimersByTime(1);
  }
  expect(requestSnapshot).toHaveBeenCalledTimes(1);
  vi.advanceTimersByTime(9_995);
  expect(requestSnapshot).toHaveBeenCalledTimes(2);
});


it('clears repair only for the exact pending snapshot from the current account registration', () => {
  vi.useFakeTimers();
  const acct = account();
  const store = new FrameStore();
  const snapshot = (seq: number) => {
    const output = frame(acct, source(seq, true));
    if (!(output?.data instanceof ArrayBuffer)) throw new Error('Expected a native snapshot');
    store.ingest(new Frame(output.data), { snapshot: true });
    return output.data;
  };
  requestFrameAccountSnapshot(acct);
  const old = snapshot(1);
  const current = snapshot(2);
  acceptFrameAccountSnapshot(acct, old);
  expect(vi.getTimerCount()).toBe(1);
  registerFrameAccount(acct, 'bybit', {});
  requestFrameAccountSnapshot(acct);
  acceptFrameAccountSnapshot(acct, current);
  expect(vi.getTimerCount()).toBe(1);
  const fresh = snapshot(3);
  acceptFrameAccountSnapshot(acct, fresh);
  expect(vi.getTimerCount()).toBe(0);
  requestFrameAccountSnapshot(acct);
  expect(requestSnapshot).toHaveBeenCalledTimes(3);
  expect(frame(acct, { op: 'frame', seq: 4, snapshot: true, data: btoa('bad envelope') })).toEqual({
    op: 'frame:gap',
    instanceId: 'inst-1',
  });
  acceptFrameAccountSnapshot(acct, fresh);
  expect(vi.getTimerCount()).toBe(1);
  acceptFrameAccountSnapshot(acct, snapshot(4));
  expect(vi.getTimerCount()).toBe(0);
});

// TEAL-81: a dropped frame voids the store's orders-read proof, so the client says so once.
describe('a lost baseline is reported as frame:gap', () => {
  it('reports a sequence gap after a baseline, and a second drop only asks for the snapshot again', () => {
    const acct = account();
    expect(frame(acct, source(0, true))).toMatchObject({ op: 'frame', snapshot: true });
    expect(frame(acct, source(5))).toEqual({ op: 'frame:gap', instanceId: 'inst-1' });
    expect(requestSnapshot).toHaveBeenCalledWith(acct);
    expect(frame(acct, source(6))).toBeNull();
  });

  it('reports a malformed frame after a baseline', () => {
    const acct = account();
    frame(acct, source(0, true));
    expect(frame(acct, { op: 'frame', seq: 1, data: 7 })).toEqual({ op: 'frame:gap', instanceId: 'inst-1' });
  });

  it('reports nothing before any baseline', () => {
    const acct = account();
    expect(frame(acct, source(3))).toBeNull();
  });
});

describe('decodeHostedFrameData (TEAL-407)', () => {
  const viaAtob = (data: string) => Uint8Array.from(atob(data), (char) => char.charCodeAt(0));
  const bytesOf = (length: number, seed: number) => {
    const bytes = new Uint8Array(length);
    for (let i = 0; i < length; i++) bytes[i] = (seed = (seed * 1103515245 + 12345) >>> 0) >>> 24;
    return bytes;
  };

  it('decodes every length and byte value exactly as atob, into a buffer of that length', () => {
    for (let length = 0; length < 300; length++) {
      const bytes = length === 256 ? Uint8Array.from({ length }, (_, i) => i) : bytesOf(length, length + 1);
      const data = Buffer.from(bytes).toString('base64');
      const decoded = decodeHostedFrameData(data);
      expect(decoded.buffer.byteLength).toBe(length);
      expect([...decoded]).toEqual([...viaAtob(data)]);
    }
  });

  it('decodes plain padded base64 without atob', () => {
    const atob = vi.spyOn(globalThis, 'atob');
    try {
      for (let length = 1; length < 64; length++) decodeHostedFrameData(Buffer.from(bytesOf(length, length)).toString('base64'));
      expect(atob).not.toHaveBeenCalled();
    } finally {
      atob.mockRestore();
    }
  });

  it('accepts and refuses exactly what atob does for input that is not plain padded base64', () => {
    // Non-canonical trailing bits (QR==, QUJ=) decode as atob does: the spare bits are ignored.
    for (const data of ['QR==', 'QUJ=', 'QUJD RA==', 'QUJDRA', 'QUJD\nRA==', 'QU=D', 'A===', 'QUJD!A==', 'QUJDRA=A', '====', 'QUJDRA==é', ' AAA']) {
      let expected: number[] | 'throws';
      try {
        expected = [...viaAtob(data)];
      } catch {
        expected = 'throws';
      }
      let actual: number[] | 'throws';
      try {
        actual = [...decodeHostedFrameData(data)];
      } catch {
        actual = 'throws';
      }
      expect(actual, data).toEqual(expected);
    }
  });

  describe('with a host decoder (TEAL-473)', () => {
    afterEach(() => setHostedFrameBase64Decoder(undefined));

    it('returns what the host decoder decoded', () => {
      const decoded = new Uint8Array([1, 2, 3]);
      const host = vi.fn(() => decoded);
      setHostedFrameBase64Decoder(host);
      expect(decodeHostedFrameData('AQID')).toBe(decoded);
      expect(host).toHaveBeenCalledWith('AQID');
    });

    it('decodes here what the host declines or fails on, accepting and refusing as atob does', () => {
      for (const host of [() => null, () => { throw new Error('native failure'); }]) {
        setHostedFrameBase64Decoder(host);
        expect([...decodeHostedFrameData('QUJDRA==')]).toEqual([65, 66, 67, 68]);
        expect([...decodeHostedFrameData('QUJDRA')]).toEqual([65, 66, 67, 68]);
        expect(() => decodeHostedFrameData('QUJD!A==')).toThrow();
      }
    });
  });
});

it('reads a shared parse without writing it', () => {
  const acct = account();
  const books = { op: 'listenOrderBook', accountName: acct, data: { symbol: 'BTCUSDT', orderbook: { bids: [], asks: [] } } };
  const sources = [books, { ...source(1, true), accountName: acct }];
  for (const msg of sources) {
    const before = JSON.stringify(msg);
    const [out] = processFrame(Object.freeze(msg), acct, 'inst-1');
    expect(out).toMatchObject({ op: msg.op, instanceId: 'inst-1' });
    expect(out).not.toHaveProperty('accountName');
    expect(JSON.stringify(msg)).toBe(before);
  }
});

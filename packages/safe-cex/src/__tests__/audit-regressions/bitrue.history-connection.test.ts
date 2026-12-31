import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { FrameStore } from '../../store/frameStore';
import { Market } from '../../types';
import { nativeFixture } from '../cutover/nativeFixture';
import { BitrueExchange } from '../reference/bitrue/bitrue.exchange';

// The engine's own test reads the same recording: sdk-rs/venues/bitrue/tests/history_connection.rs.
const RECORDED = readFileSync(
  resolve(__dirname, '../../../../../sdk-rs/venues/bitrue/tests/fixtures/candle-history.json'),
  'utf8',
);

const market = (symbol: string): Market => ({
  reduceOnlyMarket: false,
  id: symbol,
  symbol,
  base: symbol.split('-')[1],
  quote: 'USDT',
  active: true,
  precision: { amount: 0.0001, price: 0.1 },
  limits: { amount: { min: 0.0001, max: 1_000 }, leverage: { min: 1, max: 100 } },
  info: { multiplier: 0.0001 },
});

const setup = () => {
  const store = new FrameStore();
  const markets = [market('E-BTC-USDT'), market('E-DOGE-USDT')];
  store.apply(nativeFixture({ markets }, []));
  const exchange = new BitrueExchange('bitrue', { publicDataOnly: true } as any, store);
  const sockets: any[] = [];
  vi.spyOn(exchange.historyWebsocket, 'createWebsocket').mockImplementation(() => {
    const listeners: Record<string, (event?: any) => void> = {};
    const socket = {
      addEventListener: (name: string, listener: (event?: any) => void) => (listeners[name] = listener),
      send: vi.fn(),
      close: vi.fn(),
      fire: (name: string, event?: any) => listeners[name](event),
      requests: () => socket.send.mock.calls.map(([text]) => JSON.parse(text).params),
    };
    sockets.push(socket);
    return socket as any;
  });
  return { exchange, sockets };
};
const BTC = 'market_e_btcusdt_kline_60min';
const DOGE = 'market_e_dogeusdt_kline_60min';
const answer = (channel: string) => ({ data: JSON.stringify({ event_rep: 'rep', channel, data: [], status: 'ok' }) });

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

describe('Bitrue candle history', () => {
  it('asks over a connection of its own, with the end date as a number', async () => {
    const { exchange, sockets } = setup();
    const read = exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h', limit: 5, to: 1_796_097_600_000 });
    expect(exchange.publicWebsocket.ws).toBeUndefined();
    sockets[0].fire('open');
    expect(sockets[0].requests()).toEqual([
      expect.objectContaining({ channel: 'market_e_btcusdt_kline_60min', endIdx: 1_796_097_600, pageSize: 5 }),
    ]);
    sockets[0].fire('message', { data: RECORDED });
    const candles = await read;
    expect(candles.map(({ timestamp }) => timestamp)).toEqual(
      [0, 1, 2, 3, 4].map((hour) => 1_796_083_200 + hour * 3_600),
    );
    expect(candles[0].close).toBe(59497.7);
  });

  it('shares one connection, one request at a time per channel, and closes it when idle', async () => {
    const { exchange, sockets } = setup();
    const reads = ['E-BTC-USDT', 'E-BTC-USDT', 'E-DOGE-USDT'].map((symbol) =>
      exchange.fetchOHLCV({ symbol, interval: '1h' }),
    );
    sockets[0].fire('open');
    expect(sockets).toHaveLength(1);
    expect(sockets[0].requests()).toHaveLength(2);
    sockets[0].fire('message', answer(BTC));
    await reads[0];
    expect(sockets[0].requests()).toHaveLength(3);
    sockets[0].fire('message', answer(BTC));
    sockets[0].fire('message', answer(DOGE));
    await Promise.all(reads);

    expect(sockets[0].close).not.toHaveBeenCalled();
    vi.advanceTimersByTime(30_000);
    expect(sockets[0].close).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
  });

  it('fails the reads of a connection that never opens, and waits before the next dial', async () => {
    const { exchange, sockets } = setup();
    const unopened = expect(exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' })).rejects.toThrow(
      'did not open',
    );
    vi.advanceTimersByTime(5_000);
    await unopened;
    expect(sockets[0].close).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);

    const read = exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' });
    vi.advanceTimersByTime(999);
    expect(sockets).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(sockets).toHaveLength(2);
    sockets[1].fire('open');
    sockets[1].fire('message', answer(BTC));
    await read;
  });

  it('answers 30 reads queued on one channel, though the last waits longer than 5 seconds', async () => {
    const { exchange, sockets } = setup();
    const reads = Array.from({ length: 30 }, () => exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' }));
    sockets[0].fire('open');
    for (let sent = 1; sent <= 30; sent++) {
      expect(sockets[0].requests()).toHaveLength(sent);
      vi.advanceTimersByTime(400);
      sockets[0].fire('message', answer(BTC));
      await Promise.resolve();
    }
    expect(await Promise.all(reads)).toHaveLength(30);
    expect(sockets).toHaveLength(1);
  });

  it('a timeout fails only its own read, and the next on that channel gets a new connection', async () => {
    const { exchange, sockets } = setup();
    const first = expect(exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' })).rejects.toThrow(
      'did not answer the history request within 5 seconds',
    );
    sockets[0].fire('open');
    vi.advanceTimersByTime(4_000);
    const doge = exchange.fetchOHLCV({ symbol: 'E-DOGE-USDT', interval: '1h' });
    const next = exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' });
    vi.advanceTimersByTime(1_000);
    await first;
    expect(sockets[0].close).not.toHaveBeenCalled();
    sockets[0].fire('message', answer(DOGE));
    await doge;
    expect(sockets[0].close).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(1_000);
    sockets[1].fire('open');
    expect(sockets[1].requests()).toEqual([expect.objectContaining({ channel: BTC })]);
    sockets[1].fire('message', answer(BTC));
    await next;
  });

  it('a late answer frees its channel without answering the next read', async () => {
    const { exchange, sockets } = setup();
    const first = expect(exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' })).rejects.toThrow('5 seconds');
    sockets[0].fire('open');
    vi.advanceTimersByTime(5_000);
    await first;
    sockets[0].fire('message', { data: RECORDED });
    await Promise.resolve();
    const next = exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' });
    expect(sockets[0].requests()).toHaveLength(2);
    sockets[0].fire('message', answer(BTC));
    expect(await next).toEqual([]);
    expect(sockets).toHaveLength(1);
  });

  it('gives up on a read that waits 30 seconds behind others', async () => {
    const { exchange, sockets } = setup();
    const read = () => exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' });
    const slow = Array.from({ length: 7 }, read);
    sockets[0].fire('open');
    const last = expect(read()).rejects.toThrow('waited 30 seconds without being sent');
    for (const answered of slow.slice(0, 6)) {
      vi.advanceTimersByTime(4_900);
      sockets[0].fire('message', answer(BTC));
      await answered;
    }
    vi.advanceTimersByTime(600);
    await last;
    sockets[0].fire('message', answer(BTC));
    await slow[6];
  });

  it('names the reason for a bad range, an answer without data and a disposed exchange', async () => {
    const { exchange, sockets } = setup();
    const read = (range = {}) => exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h', ...range });
    await expect(read({ from: 2, to: 1 })).rejects.toThrow('Invalid candle range');
    await expect(read({ to: NaN })).rejects.toThrow('Invalid candle range');
    expect(sockets).toHaveLength(0);

    const empty = expect(read()).rejects.toThrow('Missing Bitrue candle data');
    sockets[0].fire('open');
    sockets[0].fire('message', { data: JSON.stringify({ event_rep: 'rep', channel: BTC, status: 'ok' }) });
    await empty;

    const asked = expect(read()).rejects.toThrow('Bitrue was disposed');
    exchange.dispose();
    await asked;
    await expect(read()).rejects.toThrow('Bitrue was disposed');
  });
});

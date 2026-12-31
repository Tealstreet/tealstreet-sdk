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
    sockets[0].fire('message', answer('market_e_btcusdt_kline_60min'));
    await reads[0];
    expect(sockets[0].requests()).toHaveLength(3);
    sockets[0].fire('message', answer('market_e_btcusdt_kline_60min'));
    sockets[0].fire('message', answer('market_e_dogeusdt_kline_60min'));
    await Promise.all(reads);

    expect(sockets[0].close).not.toHaveBeenCalled();
    vi.advanceTimersByTime(30_000);
    expect(sockets[0].close).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount()).toBe(0);
  });

  it('fails a read after 5 seconds with the reason, and the next one opens a new connection', async () => {
    const { exchange, sockets } = setup();
    const unopened = exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' });
    const failed = expect(unopened).rejects.toThrow('did not open within 5 seconds');
    vi.advanceTimersByTime(5_000);
    await failed;
    expect(sockets[0].close).toHaveBeenCalledTimes(1);

    const unanswered = exchange.fetchOHLCV({ symbol: 'E-BTC-USDT', interval: '1h' });
    const silent = expect(unanswered).rejects.toThrow('did not answer the history request within 5 seconds');
    expect(sockets).toHaveLength(2);
    sockets[1].fire('open');
    vi.advanceTimersByTime(5_000);
    await silent;
    expect(vi.getTimerCount()).toBe(0);
  });
});

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { createAutoStopWaits, WAIT_NOTICE_MS, type AutoStopWait } from './waits';

const long: AutoStopWait = {
  symbol: 'BTCUSD',
  side: 'long',
  reason: 'balanceUnread',
  stopped: false,
  currency: 'BTC',
};
const short: AutoStopWait = { ...long, symbol: 'ETHUSD', side: 'short', currency: 'ETH' };

let store: Record<string, readonly AutoStopWait[]>;
let warn: ReturnType<typeof vi.fn<(text: string) => void>>;
let info: ReturnType<typeof vi.fn<(text: string) => void>>;
let waits: ReturnType<typeof createAutoStopWaits>;
/** A round ended: the store as it is now is what waits. */
const round = (account = 'main') => waits.update(account, store[account]);
const pass = (ms: number) => vi.advanceTimersByTime(ms);

beforeEach(() => {
  vi.useFakeTimers();
  store = { main: [], alt: [] };
  warn = vi.fn();
  info = vi.fn();
  waits = createAutoStopWaits({ now: Date.now, warn, info, look: (account) => store[account] });
});

afterEach(() => vi.useRealTimers());

describe('what Auto SL waits for', () => {
  it('names every position without a stop once, and says once when the wait ends', () => {
    store.main = [long, short];
    round();
    pass(WAIT_NOTICE_MS - 1);
    expect(warn).not.toHaveBeenCalled();
    pass(2_000);
    expect(warn.mock.calls).toEqual([
      [
        'Auto SL is waiting. No stop on BTCUSD long (main): the BTC balance has not loaded. ' +
          'No stop on ETHUSD short (main): the ETH balance has not loaded. Place your own stop where you need one now.',
      ],
    ]);
    for (let i = 0; i < 10; i++) {
      round();
      pass(30_000);
    }
    expect(warn).toHaveBeenCalledTimes(1);
    expect(info).not.toHaveBeenCalled();
    store.main = [];
    round();
    round();
    expect(info.mock.calls).toEqual([['Auto SL is no longer waiting on BTCUSD long, ETHUSD short (main).']]);
  });

  it('says nothing of a wait that ends in time, by a round or in the store alone', () => {
    store.main = [long];
    round();
    pass(WAIT_NOTICE_MS - 1_000);
    store.main = [];
    pass(60_000);
    expect(warn).not.toHaveBeenCalled();
    round();
    expect(info).not.toHaveBeenCalled();
  });

  it('names all accounts in one line, since the terminal drops lines past a rate limit', () => {
    store = { main: [long], alt: [long, { ...short, currency: 'BTC' }] };
    round();
    pass(300);
    round('alt');
    pass(60_000);
    expect(warn.mock.calls).toEqual([
      [
        'Auto SL is waiting. No stop on BTCUSD long (main), BTCUSD long (alt), ETHUSD short (alt): the BTC balance has not loaded. ' +
          'Place your own stop where you need one now.',
      ],
    ]);
  });

  it('tells a position that keeps a stop apart, and warns again if that stop goes', () => {
    store.main = [{ ...long, stopped: true }];
    round();
    pass(60_000);
    expect(warn.mock.calls).toEqual([
      [
        'Auto SL is waiting. BTCUSD long (main) keeps its stop, but Auto SL cannot move it yet: the BTC balance has not loaded.',
      ],
    ]);
    store.main = [long];
    round();
    pass(2_000);
    expect(warn).toHaveBeenCalledTimes(2);
    expect(warn.mock.calls[1][0]).toContain('No stop on BTCUSD long (main)');
  });

  it('names a position that starts waiting later on its own', () => {
    store.main = [long];
    round();
    pass(60_000);
    store.main = [long, short];
    round();
    pass(60_000);
    expect(warn).toHaveBeenCalledTimes(2);
    expect(warn.mock.calls[1][0]).toContain('ETHUSD short');
    expect(warn.mock.calls[1][0]).not.toContain('BTCUSD');
  });

  it('says so where the account itself has not loaded', () => {
    store.main = [{ reason: 'accountLoading', stopped: false }];
    round();
    pass(60_000);
    expect(warn.mock.calls).toEqual([
      [
        'Auto SL is waiting. No position is checked on main: its positions and orders have not loaded. Place your own stop where you need one now.',
      ],
    ]);
    store.main = [];
    round();
    expect(info.mock.calls).toEqual([['Auto SL is no longer waiting on main.']]);
  });

  it('says once that another device or none maintains a wait it had named', () => {
    store.main = [long];
    round();
    waits.drop('main', true);
    expect(info).not.toHaveBeenCalled();
    round();
    pass(60_000);
    waits.drop('main', true);
    waits.drop('main', true);
    expect(info.mock.calls).toEqual([['This CLI no longer maintains Auto SL on main. BTCUSD long was still waiting.']]);
    pass(60_000);
    expect(warn).toHaveBeenCalledTimes(1);
  });

  it('dates each wait from when it was first seen, whatever its reason since', () => {
    const at = Date.now();
    store.main = [long];
    round();
    pass(40_000);
    store.main = [{ ...long, reason: 'placing' }, short];
    expect(waits.list('main')).toEqual([
      { ...long, reason: 'placing', since: at },
      { ...short, since: at + 40_000 },
    ]);
    store.main = [];
    expect(waits.list('main')).toEqual([]);
  });
});

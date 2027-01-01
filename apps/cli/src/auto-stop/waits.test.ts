import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { createAutoStopWaits, WAIT_NOTICE_MS, waitCause, waitEffect, type AutoStopWait } from './waits';

const long: AutoStopWait = {
  symbol: 'BTCUSD',
  side: 'long',
  reason: 'balanceUnread',
  stop: 'none',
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
    store.main = [{ ...long, stop: 'resting' }];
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
    store.main = [{ reason: 'accountLoading', stop: 'notSeen' }];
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
    expect(waits.list('main', store.main)).toEqual([
      { ...long, reason: 'placing', since: at },
      { ...short, since: at + 40_000 },
    ]);
    store.main = [];
    expect(waits.list('main', store.main)).toEqual([]);
  });

  it.each([
    ['balanceUnread', 'none', 'No stop on X: the BTC balance has not loaded'],
    ['turnOnPending', 'none', 'No stop on X: it was open when Auto SL was turned on and has not been checked yet'],
    [
      'listOutOfDate',
      'unproven',
      "Auto SL can't tell whether the stop is still there on X: the list of positions or orders is out of date",
    ],
    ['dataUnread', 'none', 'No stop on X: its price or position data has not loaded'],
    ['stopNotShown', 'notSeen', 'Auto SL sent a stop on X: it is not confirmed yet'],
    ['placing', 'none', 'No stop on X: Auto SL has not placed it yet'],
    ['accountLoading', 'notSeen', 'No position is checked on X: its positions and orders have not loaded'],
  ] as const)('words %s', (reason, stop, text) => {
    const wait: AutoStopWait = reason === 'accountLoading' ? { reason, stop } : { ...long, reason, stop };
    expect(`${waitEffect(wait, 'X')}: ${waitCause(wait)}`).toBe(text);
  });

  it('names the whole balance where the currency is not known', () => {
    expect(waitCause({ ...long, currency: undefined })).toBe('the account balance has not loaded');
  });

  it('never says a stop is kept where only an out-of-date list shows it', () => {
    store.main = [{ ...long, stop: 'unproven' }];
    round();
    pass(60_000);
    expect(warn.mock.calls).toEqual([
      [
        "Auto SL is waiting. Auto SL can't tell whether the stop is still there on BTCUSD long (main): " +
          'the BTC balance has not loaded, and the list of positions or orders is out of date. ' +
          'Place your own stop where you need one now.',
      ],
    ]);
  });

  it('never asks for a second stop beside one sent and not confirmed, and warns once that one is lost', () => {
    const sent: AutoStopWait = { ...long, reason: 'stopNotShown', stop: 'notSeen' };
    store.main = [sent];
    round();
    pass(60_000);
    expect(warn.mock.calls).toEqual([
      ['Auto SL is waiting. Auto SL sent a stop on BTCUSD long (main): it is not confirmed yet.'],
    ]);
    store.main = [{ ...long, reason: 'listOutOfDate', stop: 'notSeen' }];
    round();
    pass(WAIT_NOTICE_MS + 2_000);
    expect(warn).toHaveBeenCalledTimes(2);
    expect(warn.mock.calls[1][0]).toContain('Place your own stop');
  });

  it('names where a stop is missing when another position has one sent', () => {
    store.main = [{ ...long, reason: 'stopNotShown', stop: 'notSeen' }, short];
    round();
    pass(60_000);
    expect(warn.mock.calls).toEqual([
      [
        'Auto SL is waiting. Auto SL sent a stop on BTCUSD long (main): it is not confirmed yet. ' +
          'No stop on ETHUSD short (main): the ETH balance has not loaded. ' +
          'Place your own stop on ETHUSD short (main) if you need one now.',
      ],
    ]);
  });

  it('gives a list that goes out of date its own delay, and names that doubt once', () => {
    const stop = (state: AutoStopWait['stop']) => {
      store.main = [{ ...long, stop: state }];
      round();
    };
    stop('resting');
    pass(60_000);
    expect(warn).toHaveBeenCalledTimes(1);
    stop('unproven');
    pass(WAIT_NOTICE_MS - 1_000);
    stop('resting');
    pass(60_000);
    expect(warn).toHaveBeenCalledTimes(1);
    for (let i = 0; i < 3; i++) {
      stop('unproven');
      pass(60_000);
      stop('resting');
      pass(60_000);
    }
    expect(warn).toHaveBeenCalledTimes(2);
    stop('none');
    pass(2_000);
    expect(warn).toHaveBeenCalledTimes(3);
  });

  it('keeps both sides of a hedge apart', () => {
    store.main = [long, { ...long, side: 'short', stop: 'resting' }];
    round();
    pass(60_000);
    expect(warn.mock.calls).toEqual([
      [
        'Auto SL is waiting. No stop on BTCUSD long (main): the BTC balance has not loaded. ' +
          'BTCUSD short (main) keeps its stop, but Auto SL cannot move it yet: the BTC balance has not loaded. ' +
          'Place your own stop where you need one now.',
      ],
    ]);
    store.main = [long];
    round();
    expect(info.mock.calls).toEqual([['Auto SL is no longer waiting on BTCUSD short (main).']]);
  });
});

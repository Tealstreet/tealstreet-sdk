// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { OrderSide } from '../types';
import { TwapStatus } from '../webworker/twap/TwapStatus';
import { AlgoControlWatch, type SeenEnds, tabSeenEnds } from '../exchanges/rust/algoControlWatch';

const chaser = (id: string, isStopped = false) => ({ id, symbol: 'BTCUSDT', side: OrderSide.Buy, isStopped }) as never;
const twap = (id: string, status: TwapStatus) => ({ id, status }) as never;

/** What one tab's sessionStorage keeps across its reloads. */
const tabSeen = (): SeenEnds => {
  const ids = new Set<string>();
  return { has: (id) => ids.has(id), add: (id) => void ids.add(id) };
};

const setup = (seen?: SeenEnds) => {
  const rows = { activeChasers: [] as never[], activeTWAPs: [] as never[] };
  const listeners = new Set<() => void>();
  const sent: Array<[string, unknown]> = [];
  const told: string[] = [];
  const watch = new AlgoControlWatch({
    rows: () => rows,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    resend: (op, data) => {
      sent.push([op, data]);
      watch.observe(op, data);
    },
    tell: (message) => told.push(message),
    seen,
  });
  const update = (next: Partial<typeof rows>) => {
    Object.assign(rows, next);
    [...listeners].forEach((listener) => listener());
  };
  return { rows, sent, told, watch, update, listeners };
};

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

describe('a chase or TWAP stop', () => {
  it('is sent again until the rows confirm it, and says nothing when it lands', () => {
    const { rows, sent, told, watch, update, listeners } = setup();
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    vi.advanceTimersByTime(5_000);
    expect(sent).toEqual([['chaser:terminate', 'c1']]);
    update({ activeChasers: [] });
    vi.advanceTimersByTime(120_000);
    expect(sent).toHaveLength(1);
    expect(told).toEqual([]);
    // Only the tracker of running chases stays subscribed.
    expect(listeners.size).toBe(1);
  });

  it('a second click during the retries adds no second watch, and a later stop watches again', () => {
    const { rows, sent, told, watch, update } = setup();
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    watch.observe('chaser:terminate', 'c1');
    vi.advanceTimersByTime(15_000);
    expect(sent).toHaveLength(3);
    expect(told).toHaveLength(1);
    update({ activeChasers: [] });
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    vi.advanceTimersByTime(5_000);
    expect(sent).toHaveLength(4);
  });

  it('counts a stopped row as confirmed, since cancels may still be settling', () => {
    const { rows, sent, watch, update } = setup();
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    update({ activeChasers: [chaser('c1', true)] });
    vi.advanceTimersByTime(60_000);
    expect(sent).toEqual([]);
  });

  it('says it is unconfirmed at 15 s and couldn’t confirm that at 60 s, then stops sending', () => {
    const { rows, sent, told, watch } = setup();
    rows.activeTWAPs = [twap('t1', TwapStatus.Running)];
    watch.observe('twap:stop', 't1');
    vi.advanceTimersByTime(14_999);
    expect(told).toEqual([]);
    vi.advanceTimersByTime(1);
    expect(told[0]).toContain('Still trying to stop');
    vi.advanceTimersByTime(45_000);
    expect(told[1]).toContain('couldn’t confirm that');
    expect(sent).toHaveLength(11);
    expect(sent.every(([op, id]) => op === 'twap:stop' && id === 't1')).toBe(true);
    vi.advanceTimersByTime(60_000);
    expect(sent).toHaveLength(11);
    expect(told).toHaveLength(2);
  });

  it('confirms a TWAP stop on completed, and ignores a stop for a row already gone', () => {
    const { rows, sent, watch, update } = setup();
    watch.observe('twap:stop', 'gone');
    rows.activeTWAPs = [twap('t1', TwapStatus.Running)];
    watch.observe('twap:stop', 't1');
    update({ activeTWAPs: [twap('t1', TwapStatus.Completed)] });
    vi.advanceTimersByTime(60_000);
    expect(sent).toEqual([]);
  });
});

describe('a stop the user was told might not have landed', () => {
  it('ends with how the chase ended, even after couldn’t confirm that', () => {
    const { rows, sent, told, watch } = setup();
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    vi.advanceTimersByTime(60_000);
    expect(told.at(-1)).toContain('couldn’t confirm that');
    const resent = sent.length;
    // The connection returns; the server replays the chase's end.
    watch.chaseCompleted({ id: 'c1', symbol: 'BTCUSDT', size: 1, filled: 1 });
    expect(told.at(-1)).toBe('Chase on BTCUSDT filled 1 before its stop took effect.');
    vi.advanceTimersByTime(120_000);
    expect(sent).toHaveLength(resent);
    expect(told).toHaveLength(3);
  });

  it('adds nothing when the chaser already told how its retried stop ended', () => {
    const { rows, told, watch, update } = setup();
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    vi.advanceTimersByTime(60_000);
    const before = told.length;
    // The connection returns: the row goes, then the end the chaser already told.
    update({ activeChasers: [] });
    watch.chaseCompleted({ id: 'c1', symbol: 'BTCUSDT', size: 1, filled: 0, outcomeTold: true });
    vi.advanceTimersByTime(120_000);
    expect(told).toHaveLength(before);
  });

  it('says it stopped, and what filled, when the end comes during the retries', () => {
    const { rows, told, watch, update } = setup();
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    vi.advanceTimersByTime(15_000);
    watch.chaseCompleted({ id: 'c1', symbol: 'BTCUSDT', size: 1, filled: 0.4 });
    update({ activeChasers: [] });
    vi.advanceTimersByTime(60_000);
    expect(told).toEqual([
      'Still trying to stop Chase.',
      'Chase on BTCUSDT stopped after filling 0.4 of 1.',
    ]);
  });

  it('says the fill is unknown when the rows confirm it and no end follows', () => {
    const { rows, told, watch, update } = setup();
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    vi.advanceTimersByTime(60_000);
    update({ activeChasers: [] });
    vi.advanceTimersByTime(9_999);
    expect(told).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(told.at(-1)).toContain('Check your open orders and positions for fills');
  });

  it('a stop confirmed before any warning says nothing of its end', () => {
    const { rows, told, watch, update } = setup();
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    update({ activeChasers: [] });
    watch.chaseCompleted({ id: 'c1', symbol: 'BTCUSDT', size: 1, filled: 1 });
    vi.advanceTimersByTime(120_000);
    expect(told).toEqual([]);
  });

  it('a TWAP stop confirmed after the warning says so', () => {
    const { rows, told, watch, update } = setup();
    rows.activeTWAPs = [twap('t1', TwapStatus.Running)];
    watch.observe('twap:stop', 't1');
    vi.advanceTimersByTime(60_000);
    update({ activeTWAPs: [] });
    expect(told.at(-1)).toBe('TWAP has now stopped.');
  });
});

describe('a chase that ended while the page was away', () => {
  it('is told once, with what filled, when the server replays its end', () => {
    const { told, watch } = setup();
    const end = { id: 'c1', symbol: 'BTCUSDT', size: 0.001, filled: 0.001, replayed: true };
    watch.chaseCompleted(end);
    watch.chaseCompleted(end);
    watch.chaseCompleted({ id: 'c2', symbol: 'ETHUSDT', size: 1, filled: 0.4, replayed: true });
    watch.chaseCompleted({ id: 'c3', symbol: 'SOLUSDT', size: 1, filled: 0, replayed: true });
    expect(told).toEqual([
      'Chase on BTCUSDT filled 0.001 while you were away.',
      'Chase on ETHUSDT stopped while you were away, after filling 0.4 of 1.',
      'Chase on SOLUSDT stopped while you were away, with nothing filled.',
    ]);
  });

  // A reloaded tab is a new hosted device; the server replays it an end this tab already showed.
  it('is not told again after a reload, whether the tab heard it live or replayed', () => {
    const seen = tabSeen();
    const before = setup(seen);
    before.watch.chaseCompleted({ id: 'c1', symbol: 'BTCUSDT', size: 1, filled: 1 });
    before.watch.chaseCompleted({ id: 'c2', symbol: 'ETHUSDT', size: 1, filled: 1, replayed: true });
    before.watch.dispose();
    const reloaded = setup(seen);
    reloaded.watch.chaseCompleted({ id: 'c1', symbol: 'BTCUSDT', size: 1, filled: 1, replayed: true });
    reloaded.watch.chaseCompleted({ id: 'c2', symbol: 'ETHUSDT', size: 1, filled: 1, replayed: true });
    expect(before.told).toEqual(['Chase on ETHUSDT filled 1 while you were away.']);
    expect(reloaded.told).toEqual([]);
  });

  it('adds nothing for a live end, or one whose outcome the chaser already told', () => {
    const { told, watch } = setup();
    watch.chaseCompleted({ id: 'c1', symbol: 'BTCUSDT', size: 1, filled: 1 });
    watch.chaseCompleted({ id: 'c2', symbol: 'BTCUSDT', size: 1, filled: 1, replayed: true, outcomeTold: true });
    expect(told).toEqual([]);
  });
});

describe('the chase ends a tab has heard', () => {
  const storage = () => {
    const items = new Map<string, string>();
    return {
      getItem: (key: string) => items.get(key) ?? null,
      setItem: (key: string, value: string) => void items.set(key, value),
      removeItem: (key: string) => void items.delete(key),
    };
  };
  afterEach(() => vi.unstubAllGlobals());

  it('survive a reload of the tab, per venue, until an hour has passed', () => {
    vi.stubGlobal('sessionStorage', storage());
    let now = 1_000;
    const main = () => 'main';
    tabSeenEnds('bybit', main, () => now).add('c1');
    const reloaded = tabSeenEnds('bybit', main, () => now);
    expect(reloaded.has('c1')).toBe(true);
    expect(tabSeenEnds('okx', main, () => now).has('c1')).toBe(false);
    now += 60 * 60_000;
    expect(tabSeenEnds('bybit', main, () => now).has('c1')).toBe(false);
  });

  // Chase ids are a host's start ms plus its own counter: two accounts' chases can share one.
  it('are each account\'s own, even on one venue with a colliding chase id', () => {
    vi.stubGlobal('sessionStorage', storage());
    tabSeenEnds('bybit', () => 'main').add('1a2b0001');
    expect(tabSeenEnds('bybit', () => 'second').has('1a2b0001')).toBe(false);
    expect(tabSeenEnds('bybit', () => 'main').has('1a2b0001')).toBe(true);
  });

  it('keep only the newest 256', () => {
    vi.stubGlobal('sessionStorage', storage());
    const seen = tabSeenEnds('bybit', () => 'main');
    for (let i = 0; i < 300; i += 1) seen.add(`c${i}`);
    const reloaded = tabSeenEnds('bybit', () => 'main');
    expect(reloaded.has('c0')).toBe(false);
    expect(reloaded.has('c299')).toBe(true);
  });

  it('fall back to this page alone when storage throws or is missing', () => {
    vi.stubGlobal('sessionStorage', {
      getItem: () => {
        throw new Error('blocked');
      },
      setItem: () => {
        throw new Error('full');
      },
    });
    const seen = tabSeenEnds('bybit', () => 'main');
    seen.add('c1');
    expect(seen.has('c1')).toBe(true);
    vi.stubGlobal('sessionStorage', undefined);
    const bare = tabSeenEnds('bybit', () => 'main');
    bare.add('c2');
    expect(bare.has('c2')).toBe(true);
  });

  it('stay in this page until the account is named', () => {
    vi.stubGlobal('sessionStorage', storage());
    let name: string | undefined;
    const seen = tabSeenEnds('bybit', () => name);
    seen.add('c1');
    expect(seen.has('c1')).toBe(true);
    name = 'main';
    expect(tabSeenEnds('bybit', () => name).has('c1')).toBe(false);
  });
});

// The page mirror keeps one AlgoControlWatch per account; they share the tab's sessionStorage.
describe('the chase ends a tab heard, across its accounts', () => {
  afterEach(() => vi.unstubAllGlobals());
  const storage = () => {
    const items = new Map<string, string>();
    return {
      getItem: (key: string) => items.get(key) ?? null,
      setItem: (key: string, value: string) => void items.set(key, value),
      removeItem: (key: string) => void items.delete(key),
    };
  };

  // Chase ids are `{now_ms:x}{per-book sequence:x}`: two accounts' first chases in one ms share one.
  it('never hide one account’s first end behind another account’s on the same venue', () => {
    vi.stubGlobal('sessionStorage', storage());
    const main = setup(tabSeenEnds('bybit', () => 'main'));
    const sub = setup(tabSeenEnds('bybit', () => 'sub'));
    main.watch.chaseCompleted({ id: '19ad1f2e3c41', symbol: 'BTCUSDT', size: 1, filled: 1, replayed: true });
    sub.watch.chaseCompleted({ id: '19ad1f2e3c41', symbol: 'ETHUSDT', size: 2, filled: 2, replayed: true });
    expect(sub.told).toEqual(['Chase on ETHUSDT filled 2 while you were away.']);
  });
});

describe('a running chase whose engine went away', () => {
  const running = (id: string) => ({ ...(chaser(id) as object), currentOrderIds: ['o1'] }) as never;

  it('is told when its row goes and no completion follows, naming its order', () => {
    const { told, update } = setup();
    update({ activeChasers: [running('c1')] });
    update({ activeChasers: [] });
    vi.advanceTimersByTime(2_999);
    expect(told).toEqual([]);
    vi.advanceTimersByTime(1);
    expect(told).toHaveLength(1);
    // NX hostedAlgoInterruption.ts isPageEngineLostChaseNotice matches this exact prefix.
    expect(told[0]).toMatch(/^Chase on \S+ ended without a result: /);
    expect(told[0]).toContain('Its order o1 may still be open or may have filled');
    // NX unmanagedOrderRisk keeps an error toast sticky only while it says 'may still be open'.
    expect(told[0]).toContain('may still be open');
    expect(told[0]).toContain('Check your open orders and positions');
  });

  it('says nothing when the completion comes with the row, either way round', () => {
    const { told, watch, update } = setup();
    update({ activeChasers: [running('c1'), running('c2')] });
    update({ activeChasers: [running('c2')] });
    watch.chaseCompleted({ id: 'c1', symbol: 'BTCUSDT', size: 1, filled: 1 });
    watch.chaseCompleted({ id: 'c2', symbol: 'BTCUSDT', size: 1, filled: 1 });
    update({ activeChasers: [] });
    vi.advanceTimersByTime(10_000);
    expect(told).toEqual([]);
  });

  it('leaves a chase it saw stopped to whoever stopped it, as a page disposing its account does', () => {
    const { told, watch, update } = setup();
    update({ activeChasers: [running('c1')] });
    watch.observe('chaser:terminate', 'c1');
    update({ activeChasers: [] });
    vi.advanceTimersByTime(120_000);
    expect(told).toEqual([]);
  });

  it('says nothing when the row comes straight back', () => {
    const { told, update } = setup();
    update({ activeChasers: [running('c1')] });
    update({ activeChasers: [] });
    update({ activeChasers: [running('c1')] });
    vi.advanceTimersByTime(10_000);
    expect(told).toEqual([]);
  });
});

describe('a start, resume or pause', () => {
  it('is never sent again, and says so when not confirmed', () => {
    const { rows, sent, told, watch } = setup();
    rows.activeTWAPs = [twap('t1', TwapStatus.Running), twap('t2', TwapStatus.Paused)];
    watch.observe('chaser:start', { symbol: 'BTCUSDT', side: OrderSide.Buy });
    watch.observe('twap:start', { symbol: 'ETHUSDT' });
    watch.observe('twap:pause', 't1');
    watch.observe('twap:resume', 't2');
    vi.advanceTimersByTime(60_000);
    expect(sent).toEqual([]);
    expect(told).toHaveLength(4);
    expect(told.every((message) => message.includes('Check your open orders before trying again.'))).toBe(true);
  });

  it('is confirmed by a new row, or a chase that already finished', () => {
    const { told, watch, update } = setup();
    watch.observe('chaser:start', { symbol: 'BTCUSDT', side: OrderSide.Buy });
    update({ activeChasers: [chaser('c1')] });
    watch.observe('chaser:start', { symbol: 'ETHUSDT', side: OrderSide.Sell });
    watch.chaseCompleted({ symbol: 'ETHUSDT' });
    watch.observe('twap:start', { symbol: 'ETHUSDT' });
    update({ activeTWAPs: [twap('t1', TwapStatus.Running)] });
    vi.advanceTimersByTime(60_000);
    expect(told).toEqual([]);
  });

  it('a pause confirms on any status but running', () => {
    const { rows, told, watch, update } = setup();
    rows.activeTWAPs = [twap('t1', TwapStatus.Running)];
    watch.observe('twap:pause', 't1');
    update({ activeTWAPs: [twap('t1', TwapStatus.Paused)] });
    vi.advanceTimersByTime(60_000);
    expect(told).toEqual([]);
  });

  it('dispose ends every watch without a message', () => {
    const { rows, sent, told, watch, listeners } = setup();
    rows.activeChasers = [chaser('c1')];
    watch.observe('chaser:terminate', 'c1');
    watch.observe('twap:start', { symbol: 'ETHUSDT' });
    watch.dispose();
    vi.advanceTimersByTime(120_000);
    expect(sent).toEqual([]);
    expect(told).toEqual([]);
    expect(listeners.size).toBe(0);
  });
});

describe('a chase start whose caller reports it (TEAL-49)', () => {
  const claim = () => ({ claimed: undefined as boolean | undefined, onConfirmed: vi.fn(), onUnconfirmed: vi.fn() }) as {
    claimed?: boolean;
    onConfirmed: ReturnType<typeof vi.fn>;
    onUnconfirmed: ReturnType<typeof vi.fn>;
    release?: () => void;
  };
  const start = { symbol: 'BTCUSDT', side: OrderSide.Buy };

  it('is claimed, and confirmed by its row with no notice of the watch’s own', () => {
    const { told, watch, update } = setup();
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    expect(caller.claimed).toBe(true);
    update({ activeChasers: [chaser('c1')] });
    expect(caller.onConfirmed).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(60_000);
    expect(caller.onUnconfirmed).not.toHaveBeenCalled();
    expect(told).toEqual([]);
  });

  it('is confirmed by its own chase finishing between two frames: a new id, on its side', () => {
    const { watch } = setup();
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    // No id, the other side, or a replay of an old end is not its chase.
    watch.chaseCompleted({ symbol: 'BTCUSDT' });
    watch.chaseCompleted({ id: 'sell', symbol: 'BTCUSDT', side: OrderSide.Sell });
    watch.chaseCompleted({ id: 'replay', symbol: 'BTCUSDT', side: OrderSide.Buy, replayed: true });
    expect(caller.onConfirmed).not.toHaveBeenCalled();
    watch.chaseCompleted({ id: 'own', symbol: 'BTCUSDT', side: OrderSide.Buy });
    expect(caller.onConfirmed).toHaveBeenCalledTimes(1);
  });

  // Review B, F1: only this start's own chase may confirm it, since the caller says "started".
  it('not by the next slice chase of a TWAP already running on that symbol and side', () => {
    const { watch, update } = setup();
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    update({
      activeChasers: [{ id: 'slice-2', symbol: 'BTCUSDT', side: OrderSide.Buy, isStopped: false, twapId: 't1' } as never],
    });
    expect(caller.onConfirmed).not.toHaveBeenCalled();
  });

  it('not by the completion of a chase that was already running on that symbol', () => {
    const { rows, watch, update } = setup();
    rows.activeChasers = [{ id: 'old', symbol: 'BTCUSDT', side: OrderSide.Sell, isStopped: false } as never];
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    watch.chaseCompleted({ id: 'old', symbol: 'BTCUSDT', filled: 1 });
    update({ activeChasers: [] });
    expect(caller.onConfirmed).not.toHaveBeenCalled();
  });

  it('not by the end of a chase already running on its own side', () => {
    const { rows, watch } = setup();
    rows.activeChasers = [chaser('old')];
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    watch.chaseCompleted({ id: 'old', symbol: 'BTCUSDT', side: OrderSide.Buy, filled: 1 });
    expect(caller.onConfirmed).not.toHaveBeenCalled();
  });

  it('not by an end heard before it was sent, on a later frame', () => {
    const { watch, update } = setup();
    watch.chaseCompleted({ id: 'earlier', symbol: 'BTCUSDT', side: OrderSide.Buy });
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    update({});
    expect(caller.onConfirmed).not.toHaveBeenCalled();
  });

  it('not, after onUnconfirmed, by a later completion of an unrelated chase on that symbol', () => {
    const { rows, watch } = setup();
    rows.activeChasers = [{ id: 'old', symbol: 'BTCUSDT', side: OrderSide.Buy, isStopped: false } as never];
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    vi.advanceTimersByTime(15_000);
    vi.advanceTimersByTime(600_000);
    watch.chaseCompleted({ id: 'old', symbol: 'BTCUSDT', filled: 1 });
    expect(caller.onConfirmed).not.toHaveBeenCalled();
  });

  it('not by the end of a chase it cannot tell from a TWAP slice', () => {
    const { watch, update } = setup();
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    // A slice the rows showed, gone before its end arrives.
    update({
      activeChasers: [{ id: 'slice-3', symbol: 'BTCUSDT', side: OrderSide.Buy, isStopped: false, twapId: 't1' } as never],
    });
    update({ activeChasers: [] });
    watch.chaseCompleted({ id: 'slice-3', symbol: 'BTCUSDT', side: OrderSide.Buy });
    // A TWAP running on that side: an unseen end may be its slice.
    update({ activeTWAPs: [{ id: 't2', symbol: 'BTCUSDT', side: OrderSide.Buy } as never] });
    watch.chaseCompleted({ id: 'unseen', symbol: 'BTCUSDT', side: OrderSide.Buy });
    expect(caller.onConfirmed).not.toHaveBeenCalled();
  });

  it('tells the caller, not the user, at 15 s, then still hears a late row until released', () => {
    const { told, watch, update, listeners } = setup();
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    vi.advanceTimersByTime(14_999);
    expect(caller.onUnconfirmed).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);
    expect(caller.onUnconfirmed).toHaveBeenCalledTimes(1);
    expect(told).toEqual([]);

    // Another side or symbol is not its row; a stopped new row is: that chase ran.
    update({ activeChasers: [{ id: 'sell', symbol: 'BTCUSDT', side: OrderSide.Sell, isStopped: false } as never] });
    expect(caller.onConfirmed).not.toHaveBeenCalled();
    update({ activeChasers: [chaser('late', true)] });
    expect(caller.onConfirmed).toHaveBeenCalledTimes(1);
    expect(listeners.size).toBe(1);
  });

  it('hears nothing once released', () => {
    const { watch, update, listeners } = setup();
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    vi.advanceTimersByTime(15_000);
    caller.release?.();
    update({ activeChasers: [chaser('late')] });
    expect(caller.onConfirmed).not.toHaveBeenCalled();
    expect(listeners.size).toBe(1);
  });

  // Review B, F2: one verdict, then at most one late confirmation; nothing after release or a verdict on dispose.
  it('confirms once, however many frames show its row, and a later dispose says nothing', () => {
    const { watch, update } = setup();
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    update({ activeChasers: [chaser('c1')] });
    update({ activeChasers: [chaser('c1'), chaser('c2')] });
    watch.dispose();
    expect(caller.onConfirmed).toHaveBeenCalledTimes(1);
    expect(caller.onUnconfirmed).not.toHaveBeenCalled();
  });

  it('says unconfirmed once: a dispose after it, or after a late confirmation, adds nothing', () => {
    const first = setup();
    const caller = claim();
    first.watch.observe('chaser:start', start, caller);
    vi.advanceTimersByTime(15_000);
    first.watch.dispose();
    expect(caller.onUnconfirmed).toHaveBeenCalledTimes(1);

    const second = setup();
    const late = claim();
    second.watch.observe('chaser:start', start, late);
    vi.advanceTimersByTime(15_000);
    second.update({ activeChasers: [chaser('late')] });
    second.update({ activeChasers: [chaser('late'), chaser('later')] });
    second.watch.dispose();
    expect(late.onUnconfirmed).toHaveBeenCalledTimes(1);
    expect(late.onConfirmed).toHaveBeenCalledTimes(1);
  });

  it('says nothing at all once released, before or after its verdict, dispose included', () => {
    const { watch, update } = setup();
    const early = claim();
    watch.observe('chaser:start', start, early);
    early.release?.();
    vi.advanceTimersByTime(15_000);
    update({ activeChasers: [chaser('c1')] });
    watch.dispose();
    expect(early.onConfirmed).not.toHaveBeenCalled();
    expect(early.onUnconfirmed).not.toHaveBeenCalled();
  });

  it('takes only a whole claim: both callbacks, or the generic notice', () => {
    const { told, watch } = setup();
    const half = { onConfirmed: vi.fn() } as { onConfirmed: () => void; claimed?: boolean };
    watch.observe('chaser:start', start, half);
    expect(half.claimed).toBeUndefined();
    vi.advanceTimersByTime(15_000);
    expect(told).toHaveLength(1);
  });

  it('never leaves its caller waiting when the watch is disposed', () => {
    const { told, watch } = setup();
    const caller = claim();
    watch.observe('chaser:start', start, caller);
    watch.dispose();
    expect(caller.onUnconfirmed).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(60_000);
    expect(caller.onUnconfirmed).toHaveBeenCalledTimes(1);
    expect(told).toEqual([]);
  });

  it('leaves an unclaimed start to the generic notice', () => {
    const { told, watch } = setup();
    watch.observe('chaser:start', start, { something: 'else' });
    vi.advanceTimersByTime(15_000);
    expect(told).toHaveLength(1);
  });
});

describe('chaser controls across an owner replacement', () => {
  it.each(['resend', 'start confirmation', 'missing completion', 'late outcome'] as const)(
    'retires A with a pending %s while B controls the same symbol and chase id',
    (phase) => {
      const a = setup();
      a.update({ activeChasers: [chaser('same-id')] });
      if (phase === 'missing completion') a.update({ activeChasers: [] });
      else if (phase === 'start confirmation') {
        a.watch.observe('chaser:start', { symbol: 'BTCUSDT', side: OrderSide.Buy });
      } else {
        a.watch.observe('chaser:terminate', 'same-id');
        if (phase === 'late outcome') {
          vi.advanceTimersByTime(60_000);
          a.update({ activeChasers: [] });
        }
      }
      expect(vi.getTimerCount()).toBeGreaterThan(0);
      a.watch.dispose();
      const aSent = [...a.sent];
      const aTold = [...a.told];
      const b = setup();
      try {
        b.update({ activeChasers: [chaser('same-id')] });
        // No operation from A is replayed into the replacement account.
        vi.advanceTimersByTime(120_000);
        expect(a.sent).toEqual(aSent);
        expect(a.told).toEqual(aTold);
        expect(a.listeners.size).toBe(0);
        expect(b.sent).toEqual([]);
        expect(b.told).toEqual([]);
        expect(b.rows.activeChasers).toEqual([chaser('same-id')]);

        // B's own stop still retries and confirms normally after A retires.
        b.watch.observe('chaser:terminate', 'same-id');
        vi.advanceTimersByTime(15_000);
        expect(b.sent).toEqual(Array.from({ length: 3 }, () => ['chaser:terminate', 'same-id']));
        expect(b.told).toEqual(['Still trying to stop Chase.']);
        b.update({ activeChasers: [] });
        b.watch.chaseCompleted({ id: 'same-id', symbol: 'BTCUSDT', size: 1, filled: 0.4 });
        vi.advanceTimersByTime(120_000);
        expect(b.told.at(-1)).toBe('Chase on BTCUSDT stopped after filling 0.4 of 1.');
        expect(b.sent).toHaveLength(3);
        expect(a.sent).toEqual(aSent);
        expect(a.told).toEqual(aTold);
      } finally {
        b.watch.dispose();
      }
      expect(vi.getTimerCount()).toBe(0);
    },
  );
});

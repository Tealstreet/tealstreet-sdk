import { beforeEach, describe, expect, it, vi } from 'vitest';

import type { ExchangeLike } from '@tealstreet/cli-core';
import { OrderSide } from '@tealstreet/safe-cex/src/types';
import type { AutoStopCore } from './core';
import { createOneShotAutoStop, type OneShotAutoStop } from './one-shot';

/** A one-shot command has no maintainer: what the crate is asked with, and what is refused. The rules themselves
 * are the crate's (`js/tests.rs`, and `one-shot.wasm.test.ts` on the real one). */

const exchange = { name: 'bybit', store: { markets: [{ symbol: 'BTCUSDT' }] } } as unknown as ExchangeLike;
const answer = {
  symbol: 'BTCUSDT',
  side: 'long',
  trigger: 59_000,
  restless: false,
  entryIds: ['e-1'],
  mayBePlaced: true,
} as const;

let current: boolean;
let on: boolean;
let stored: { frozen: unknown };
let core: Record<string, ReturnType<typeof vi.fn>>;
let createCore: ReturnType<typeof vi.fn>;
let refreshSettings: ReturnType<typeof vi.fn>;
let persistOwned: ReturnType<typeof vi.fn>;
let host: OneShotAutoStop;

beforeEach(() => {
  current = true;
  on = true;
  stored = { frozen: { main: { BTCUSDT: { long: { maxLoss: 300 } } } } };
  core = {
    setSettings: vi.fn(),
    active: vi.fn(() => true),
    admitOrder: vi.fn(() => ({ kind: 'admitted' })),
    noteOwnEntry: vi.fn(),
    takeOwnedRecord: vi.fn(() => ({ entries: 1 })),
  };
  createCore = vi.fn(() => core as unknown as AutoStopCore);
  refreshSettings = vi.fn(async () => undefined);
  persistOwned = vi.fn(async () => undefined);
  host = createOneShotAutoStop({
    createCore: createCore as never,
    readSettings: () => ({
      settings: { enabled: true, autoStopLoss: on } as never,
      excluded: {},
      owned: {},
      frozen: stored.frozen,
      plannedStops: {},
    }),
    settingsCurrent: () => current,
    settingsProblem: () => 'the server answered 503',
    refreshSettings: refreshSettings as never,
    persistOwned: persistOwned as never,
    now: () => 7,
  });
});

const admit = () =>
  host.admit({
    exchange,
    account: 'main',
    inputOf: () => ({ order: { symbol: 'BTCUSDT', side: OrderSide.Buy } }) as never,
    apply: (outcome) => outcome as unknown as { kind: string; message?: string },
  });

describe('an opening from a one-shot command under Auto SL', () => {
  it('is priced on the stored frozen max loss, with the stops staying where they are', async () => {
    expect(host.active(exchange, 'main', 'BTCUSDT', 'long')).toBe(true);
    await expect(admit()).resolves.toEqual({ kind: 'admitted' });
    expect(createCore).toHaveBeenCalledWith(expect.objectContaining({ frozen: stored.frozen }));
    expect(core.admitOrder).toHaveBeenCalledWith(expect.objectContaining({ stopsStay: true, at: 7 }));
    expect(refreshSettings).not.toHaveBeenCalled();
  });

  it('reads the settings again when they are not current, and prices on the new record', async () => {
    expect(host.active(exchange, 'main', 'BTCUSDT', 'long')).toBe(true);
    current = false;
    refreshSettings.mockImplementation(async () => {
      current = true;
      stored = { frozen: { main: { BTCUSDT: { long: { maxLoss: 100 } } } } };
    });
    await expect(admit()).resolves.toEqual({ kind: 'admitted' });
    expect(core.setSettings).toHaveBeenLastCalledWith(expect.objectContaining({ frozen: stored.frozen }));
  });

  it('refuses and says so when the record cannot be read', async () => {
    current = false;
    const refused = await admit();
    expect(refused).toEqual({
      kind: 'refused',
      message:
        'Not sent. Auto SL could not read the max loss saved for this position: the server answered 503. Try again in a moment.',
    });
    expect(core.admitOrder).not.toHaveBeenCalled();
  });

  it('refuses, rather than going out unpriced, with no engine', async () => {
    createCore.mockReturnValue(undefined);
    expect(host.active(exchange, 'main', 'BTCUSDT', 'long')).toBe(true);
    await expect(admit()).resolves.toEqual({
      kind: 'refused',
      message: expect.stringMatching(/engine is not loaded/),
    });
  });

  it('is not Auto SL’s while it is off, or on a side the crate says it does not govern', () => {
    core.active.mockReturnValue(false);
    expect(host.active(exchange, 'main', 'BTCUSDT', 'long')).toBe(false);
    core.active.mockReturnValue(true);
    on = false;
    expect(host.active(exchange, 'main', 'BTCUSDT', 'long')).toBe(false);
  });

  it('records the stop it carried as Auto SL’s before the process exits', async () => {
    await admit();
    let saved: () => void = () => undefined;
    persistOwned.mockImplementation(() => new Promise<void>((resolve) => (saved = resolve)));
    host.noteOwnEntry(exchange, 'main', answer);
    expect(core.noteOwnEntry).toHaveBeenCalledWith({ account: 'main', exchangeName: 'bybit', ...answer, now: 7 });
    let flushed = false;
    const flush = host.flush().then((problem) => {
      flushed = true;
      return problem;
    });
    await vi.waitFor(() => expect(persistOwned).toHaveBeenCalledWith({ entries: 1 }));
    expect(flushed).toBe(false);
    saved();
    await expect(flush).resolves.toBeUndefined();
  });

  it('tries the record twice, then says it was not saved', async () => {
    await admit();
    persistOwned.mockRejectedValue(new Error('offline'));
    host.noteOwnEntry(exchange, 'main', answer);
    await expect(host.flush()).resolves.toMatch(/could not save that the stop on this order is its own \(offline\)/);
    expect(persistOwned).toHaveBeenCalledTimes(2);
    await expect(host.flush()).resolves.toBeUndefined();
  });

  it.each(['chase', 'TWAP'] as const)('refuses a %s with its true cause', (kind) => {
    expect(host.algoStart({ input: { kind } as never })).toEqual({
      kind: 'refused',
      message: `Not started. Auto SL has to move the stop as this ${kind} fills, and only the interactive CLI does that. Start it there.`,
    });
  });
});

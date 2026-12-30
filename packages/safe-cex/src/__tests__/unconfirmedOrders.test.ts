import type { UnconfirmedOrders } from '../unconfirmedOrders';

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { expect, it } from 'vitest';

import {
  mayHoldUnconfirmedOrder,
  mergeUnconfirmedOrders,
  readUnconfirmedOrders,
  UNCONFIRMED_AFTER_CANCEL_ALL,
} from '../unconfirmedOrders';

const coins = (...held: { symbol: string; side?: 'buy' | 'sell' }[]): UnconfirmedOrders => ({
  kind: 'coins',
  coins: held,
});

it('reads the three answers, and takes anything else for "cannot tell"', () => {
  expect(readUnconfirmedOrders({ kind: 'account' })).toEqual({ kind: 'account' });
  expect(readUnconfirmedOrders({ kind: 'coins', coins: [] })).toEqual(coins());
  expect(
    readUnconfirmedOrders({
      kind: 'coins',
      coins: [
        { symbol: 'BTCUSDT', side: 'buy' },
        { symbol: 'ETHUSDT', side: 'both' },
      ],
    }),
  ).toEqual(coins({ symbol: 'BTCUSDT', side: 'buy' }, { symbol: 'ETHUSDT' }));
  expect(readUnconfirmedOrders({ kind: 'coins', coins: [{ symbol: 'BTCUSDT' }, { symbol: '' }] })).toEqual({
    kind: 'account',
  });
  for (const answer of [
    undefined,
    null,
    'BTCUSDT',
    [],
    {},
    { kind: 'later' },
    { kind: 'coins' },
    { kind: 'coins', coins: [{}] },
  ])
    expect(readUnconfirmedOrders(answer)).toEqual({ kind: 'cannotTell' });
});

it('merges what two engines know, and says no more than both can', () => {
  const [btc, eth] = [{ symbol: 'BTCUSDT', side: 'buy' } as const, { symbol: 'ETHUSDT', side: 'sell' } as const];
  const [account, cannotTell] = [{ kind: 'account' } as const, { kind: 'cannotTell' } as const];
  const cases: [UnconfirmedOrders, UnconfirmedOrders, UnconfirmedOrders][] = [
    [coins(), coins(), coins()],
    [coins(btc), coins(), coins(btc)],
    [coins(btc), coins(eth), coins(btc, eth)],
    [coins(btc), coins(btc), coins(btc)],
    [coins(btc), coins({ ...btc, side: 'sell' }), coins({ symbol: 'BTCUSDT' })],
    [coins(btc), coins({ symbol: 'BTCUSDT' }), coins({ symbol: 'BTCUSDT' })],
    [coins(btc), account, account],
    [cannotTell, account, account],
    [coins(btc), cannotTell, account],
    [coins(), cannotTell, cannotTell],
    [cannotTell, cannotTell, cannotTell],
  ];
  for (const [a, b, merged] of cases) {
    expect(mergeUnconfirmedOrders(a, b)).toEqual(merged);
    expect(mergeUnconfirmedOrders(b, a).kind).toBe(merged.kind);
  }
});

it('matches a scope by coin and side, and an unknown side or coin always', () => {
  const buy = coins({ symbol: 'BTCUSDT', side: 'buy' });
  expect(mayHoldUnconfirmedOrder(buy, {})).toBe(true);
  expect(mayHoldUnconfirmedOrder(buy, { symbols: ['BTCUSDT'], side: 'buy' })).toBe(true);
  expect(mayHoldUnconfirmedOrder(buy, { symbols: ['BTCUSDT'], side: 'sell' })).toBe(false);
  expect(mayHoldUnconfirmedOrder(buy, { symbols: ['ETHUSDT'] })).toBe(false);
  expect(mayHoldUnconfirmedOrder(coins({ symbol: 'BTCUSDT' }), { side: 'sell' })).toBe(true);
  expect(mayHoldUnconfirmedOrder({ kind: 'account' }, { symbols: ['ETHUSDT'], side: 'sell' })).toBe(true);
  expect(mayHoldUnconfirmedOrder({ kind: 'cannotTell' }, {})).toBe(false);
  expect(mayHoldUnconfirmedOrder(coins(), {})).toBe(false);
});

it("says it in the engine's own words", () => {
  const engine = readFileSync(resolve(__dirname, '../../../../sdk-rs/engine/src/engine.rs'), 'utf8');
  const [, text] = /const UNCERTAIN_AFTER_CANCEL_ALL: &str =\s*"([^"]+)";/.exec(engine) ?? [];
  expect(text).toBe(UNCONFIRMED_AFTER_CANCEL_ALL);
});

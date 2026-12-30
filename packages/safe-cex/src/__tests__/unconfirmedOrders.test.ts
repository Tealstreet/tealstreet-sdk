import type { UnconfirmedOrders } from '../unconfirmedOrders';

import { expect, it } from 'vitest';

import { mayHoldUnconfirmedOrder, readUnconfirmedOrders } from '../unconfirmedOrders';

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

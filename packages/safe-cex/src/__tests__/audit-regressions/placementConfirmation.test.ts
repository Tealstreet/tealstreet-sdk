// @vitest-environment node
import type { ExchangeName, PlaceOrderOpts } from '../../types';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import sharedCases from '../../../../../sdk-rs/algos/runtime/tests/fixtures/placement-decisions.json';
import {
  decidesAfterAnswer,
  PLACEMENT_DECISION_WAIT_MS,
  placementFailure,
  PlacementWatch,
} from '../../exchanges/rust/placementConfirmation';
import { OrderSide, OrderType } from '../../types';

const market: PlaceOrderOpts = { symbol: 'BTCUSD', type: OrderType.Market, side: OrderSide.Buy, amount: 1 };
const accepted = (orderId: string) => ({
  code: 'order.accepted',
  level: 'info' as const,
  message: '',
  fields: { orderId },
});
const refused = (orderId: string, message: string, orderType = 'market') => ({
  code: 'order.rejected',
  level: 'error' as const,
  message,
  fields: { orderId, orderType, kind: 'rejected', outcome: 'rejected' },
});
const watchOn = (name: ExchangeName = 'paradex', orders = [market]) => new PlacementWatch(name, orders);
const decide = async (ids: string[], events: Parameters<PlacementWatch['receiveEvent']>[0][], fills: string[] = []) => {
  const watch = watchOn();
  events.forEach(watch.receiveEvent);
  for (const orderId of fills) watch.receiveFill({ orderId } as Parameters<PlacementWatch['receiveFill']>[0]);
  const settled = watch.settle(ids);
  await vi.advanceTimersByTimeAsync(PLACEMENT_DECISION_WAIT_MS);
  return settled;
};

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

it('waits only on venues proven to decide on their stream', () => {
  const venues = ['paradex', 'apexomni', 'blofin', 'kucoin', 'lighter', 'mexc'] as const;
  expect(venues.map(decidesAfterAnswer)).toEqual(venues.map(() => true));
  expect(decidesAfterAnswer('okx')).toBe(false);
});

describe('settle', () => {
  it('returns as soon as the last order is decided', async () => {
    const watch = watchOn();
    watch.receiveEvent(accepted('a'));
    let done = false;
    void watch.settle(['a', 'b']).then(() => (done = true));
    await vi.advanceTimersByTimeAsync(100);
    expect(done).toBe(false);
    watch.receiveEvent(refused('b', 'no margin'));
    await vi.advanceTimersByTimeAsync(0);
    expect(done).toBe(true);
  });

  it('stops at the limit and names what is still undecided', async () => {
    expect(await decide(['a', 'b'], [accepted('a')])).toMatchObject({ live: ['a'], refused: [], undecided: ['b'] });
  });

  it.each([
    ['mexc', market, 5, 250],
    ['blofin', market, 5, 250],
    ['blofin', { ...market, reduceOnly: true }, 2_500, 3_000],
  ] as const)('on %s an order that shows as open and is then cancelled was refused', async (name, order, gap, hold) => {
    const watch = watchOn(name, [order]);
    watch.receiveEvent(accepted('a'));
    const settled = watch.settle(['a']);
    await vi.advanceTimersByTimeAsync(gap);
    watch.receiveEvent(refused('a', 'cancelled'));
    expect(await settled).toMatchObject({ live: [], refused: [{ error: { message: 'cancelled' } }] });

    const open = watchOn(name, [order]);
    let done = false;
    open.receiveEvent(accepted('a'));
    void open.settle(['a']).then(() => (done = true));
    await vi.advanceTimersByTimeAsync(hold - 1);
    expect(done).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    expect(done).toBe(true);
  });

  it('counts a fill at once, without the hold', async () => {
    const watch = watchOn('mexc');
    watch.receiveFill({ orderId: 'a' } as Parameters<PlacementWatch['receiveFill']>[0]);
    expect(await watch.settle(['a'])).toMatchObject({ live: ['a'], refused: [], undecided: [] });
  });
});

// The same cases run against the Rust copy of these rules, in `sdk-rs/algos/runtime/src/decisions.rs`.
it.each(sharedCases)(
  'shared with Rust: $name',
  async ({ orders, ids, heard, endsWait, live, refused: gone, undecided }) => {
    const sent = orders.map((order) => ({ ...market, ...order }) as PlaceOrderOpts);
    const watch = watchOn('paradex', sent);
    for (const event of heard as Record<string, string>[]) {
      if (event.fill) watch.receiveFill({ orderId: event.fill } as Parameters<PlacementWatch['receiveFill']>[0]);
      else if (event.accepted) watch.receiveEvent(accepted(event.accepted));
      else {
        const { fields, ...row } = refused(event.refused, event.refused, event.orderType);
        watch.receiveEvent({ ...row, fields: { ...fields, filled: event.filled } } as never);
      }
    }
    let done = false;
    const settled = watch.settle(ids).finally(() => (done = true));
    await vi.advanceTimersByTimeAsync(0);
    expect(done).toBe(endsWait);
    await vi.advanceTimersByTimeAsync(PLACEMENT_DECISION_WAIT_MS);
    const decisions = await settled;
    expect(decisions).toMatchObject({ live, undecided });
    expect(decisions.refused.map(({ id }) => id)).toEqual(gone);
  },
);

describe('placementFailure', () => {
  it('is nothing when every order was taken', async () => {
    expect(placementFailure('Venue', [market], ['a'], await decide(['a'], [accepted('a')]))).toBeUndefined();
  });

  it('keeps a lone refusal word for word, as rejected', async () => {
    const error = placementFailure('Venue', [market], ['a'], await decide(['a'], [refused('a', 'no margin')]));
    expect(error).toMatchObject({ message: 'no margin', outcome: 'rejected' });
    expect(error?.partialOrderIds).toBeUndefined();
  });

  it('says a position is open without its stop and never calls that rejected', async () => {
    const orders = [{ ...market, stopLoss: 90 }];
    const decisions = await decide(['a', 's'], [accepted('a'), refused('s', 'bad trigger', 'stop_market')]);
    const error = placementFailure('Venue', orders, ['a', 's'], decisions);
    expect(error?.message).toBe(
      'bad trigger. If your position is open, it has no stop loss from this order. Placed: ID a.',
    );
    expect(error?.outcome).toBeUndefined();
    expect(error?.partialOrderIds).toEqual(['a']);
  });

  it('calls a resting limit entry an open order until it fills', async () => {
    const orders = [{ ...market, type: OrderType.Limit, price: 100, stopLoss: 90 }];
    const events = [accepted('a'), refused('s', 'bad trigger', 'stop_market')];
    const resting = placementFailure('Venue', orders, ['a', 's'], await decide(['a', 's'], events));
    const filled = placementFailure('Venue', orders, ['a', 's'], await decide(['a', 's'], events, ['a']));
    expect(resting?.message).toContain('Your entry order is open and has no stop loss');
    expect(filled?.message).toContain('If your position is open, it has no stop loss');
  });

  it('is unknown with every possible id when an order has no decision', async () => {
    const error = placementFailure(
      'Venue',
      [market, market],
      ['a', 'b'],
      await decide(['a', 'b'], [refused('a', 'no margin')]),
    );
    expect(error).toMatchObject({ outcome: 'unknown', partialOrderIds: ['b'] });
    expect(error?.message).toContain('Venue hasn’t confirmed ID b.');
    expect(error?.message).toContain('Check your open orders before trying again.');
  });

  it.each([
    'We couldn’t confirm this change: the exchange said "Service busy" (50001). Check your open orders before trying again.',
    'The exchange reply didn’t confirm this change. Check your open orders before trying again.',
  ])('keeps the exchange’s own reason and asks to check open orders once: %s', async (message) => {
    const failure = Object.assign(new Error(message), { outcome: 'unknown', venueCode: '50001' });
    const error = placementFailure('Venue', [market, market], ['a'], await decide(['a'], []), failure);
    expect(error).toMatchObject({ outcome: 'unknown', venueCode: '50001', partialOrderIds: ['a'] });
    expect(error?.message.startsWith(message)).toBe(true);
    expect(error?.message.match(/Check your open orders/g)).toHaveLength(1);
  });

  it('counts an order refused after part of it filled as placed', async () => {
    const decisions = await decide(['a'], [refused('a', 'cancelled')], ['a']);
    expect(placementFailure('Venue', [market], ['a'], decisions)).toBeUndefined();
    const named = refused('a', 'cancelled');
    const partly = await decide(['a'], [{ ...named, fields: { ...named.fields, filled: 1 } }] as never);
    expect(placementFailure('Venue', [market], ['a'], partly)).toBeUndefined();
  });

  // TEAL-1283: the same shape was once called placed on Lighter.
  it('never calls a stop placed when the venue closed it after part of it filled', async () => {
    const stop = refused('s', 'closed by the venue', 'stop_market');
    const closed = { ...stop, fields: { ...stop.fields, filled: 0.4 } };
    const bracket = watchOn('paradex', [{ ...market, stopLoss: 90 }]);
    bracket.receiveEvent(accepted('a'));
    bracket.receiveFill({ orderId: 's' } as Parameters<PlacementWatch['receiveFill']>[0]);
    const settled = bracket.settle(['a', 's']);
    await vi.advanceTimersByTimeAsync(50);
    bracket.receiveEvent(closed);
    const error = placementFailure('Venue', [{ ...market, stopLoss: 90 }], ['a', 's'], await settled);
    expect(error?.message).toBe(
      'closed by the venue. Part of the stop loss had already filled. If your position is open, it has no stop loss from this order. Placed: ID a.',
    );
    expect(error?.outcome).toBeUndefined();
    expect(error?.partialOrderIds).toEqual(['a', 's']);

    const alone = { ...market, type: OrderType.StopLoss, price: 90 };
    const watch = watchOn('paradex', [alone]);
    watch.receiveEvent(closed);
    const single = placementFailure('Venue', [alone], ['s'], await watch.settle(['s']));
    expect(single?.message).toContain('closed by the venue');
    expect(single?.outcome).toBeUndefined();
    expect(single?.partialOrderIds).toEqual(['s']);
  });

  it('keeps an entry that filled in part and says its stop was refused', async () => {
    const entry = refused('a', 'no liquidity');
    const decisions = await decide(
      ['a', 's'],
      [{ ...entry, fields: { ...entry.fields, filled: 1 } } as never, refused('s', 'too large', 'stop_market')],
    );
    const error = placementFailure('Venue', [{ ...market, stopLoss: 90 }], ['a', 's'], decisions);
    expect(error?.message).toBe(
      'too large. If your position is open, it has no stop loss from this order. Placed: ID a.',
    );
  });
});

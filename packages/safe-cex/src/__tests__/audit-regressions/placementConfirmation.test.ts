// @vitest-environment node
import type { PlaceOrderOpts } from '../../types';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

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
const decide = async (ids: string[], events: Parameters<PlacementWatch['receiveEvent']>[0][], fills: string[] = []) => {
  const watch = new PlacementWatch();
  events.forEach(watch.receiveEvent);
  for (const orderId of fills) watch.receiveFill({ orderId } as Parameters<PlacementWatch['receiveFill']>[0]);
  const settled = watch.settle(ids);
  await vi.advanceTimersByTimeAsync(PLACEMENT_DECISION_WAIT_MS);
  return settled;
};

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

it('waits only on venues proven to decide on their stream', () => {
  expect(decidesAfterAnswer('paradex')).toBe(true);
  expect(decidesAfterAnswer('okx')).toBe(false);
});

describe('settle', () => {
  it('returns as soon as the last order is decided', async () => {
    const watch = new PlacementWatch();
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
});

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
      'bad trigger. Your position is open and has no stop loss from this order. Placed: ID a.',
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
    expect(filled?.message).toContain('Your position is open and has no stop loss');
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

  it('counts an order refused after part of it filled as placed', async () => {
    const decisions = await decide(['a'], [refused('a', 'cancelled')], ['a']);
    expect(placementFailure('Venue', [market], ['a'], decisions)).toBeUndefined();
  });
});

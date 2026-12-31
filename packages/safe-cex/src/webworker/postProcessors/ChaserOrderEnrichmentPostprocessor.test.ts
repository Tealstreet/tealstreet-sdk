import type { ActiveChaser, ExchangeName, ExchangeOptions, Order, StoreData, Writable } from '../../types';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, OrderType } from '../../types';
import { ChaserOrderEnrichmentPostprocessor } from './ChaserOrderEnrichmentPostprocessor';

const createOrder = (id: string, extra?: Order['extra']): Order => ({
  id,
  status: OrderStatus.Open,
  symbol: 'BTCUSDT',
  type: OrderType.Limit,
  side: OrderSide.Buy,
  price: 50_000,
  amount: 1,
  filled: 0,
  remaining: 1,
  reduceOnly: false,
  lastUpdate: 1,
  extra,
});

describe('ChaserOrderEnrichmentPostprocessor', () => {
  it('tags orders owned by an active chaser on new rows, leaving its input rows untouched', () => {
    const processor = new ChaserOrderEnrichmentPostprocessor(
      'test-account',
      'bybit' as ExchangeName,
      {} as ExchangeOptions,
    );
    const chasedOrder = createOrder('chased-order', { remainingNative: 1 });
    const manualOrder = createOrder('manual-order');
    const input = [chasedOrder, manualOrder];
    const store = {
      activeChasers: [
        { id: 'chase-1', attempts: 2, maxAttempts: 5, currentOrderIds: ['chased-order'] },
      ] as ActiveChaser[],
      orders: input,
    } as unknown as Writable<StoreData>;

    processor.process(store);

    const [tagged, manual] = store.orders;
    expect(tagged.extra).toEqual({
      remainingNative: 1,
      isFromChaser: true,
      chaserId: 'chase-1',
      chaserAttempts: 2,
      chaserMaxAttempts: 5,
    });
    expect(manual).toBe(manualOrder);
    // FrameStore keeps rows across frames, so the input array and rows stay as they were.
    expect(input).toEqual([chasedOrder, manualOrder]);
    expect(chasedOrder.extra).toEqual({ remainingNative: 1 });
  });

  it('keeps the orders array when no chaser owns an order', () => {
    const processor = new ChaserOrderEnrichmentPostprocessor(
      'test-account',
      'bybit' as ExchangeName,
      {} as ExchangeOptions,
    );
    const orders = [createOrder('manual-order')];
    const store = { activeChasers: [], orders } as unknown as Writable<StoreData>;
    processor.process(store);
    expect(store.orders).toBe(orders);
  });
});

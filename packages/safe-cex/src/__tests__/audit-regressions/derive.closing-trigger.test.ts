import type { Market, PlaceOrderOpts } from '../../types';
import type { DeriveWireOrder } from '../reference/derive/derive.account';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderType } from '../../types';
import { mapDeriveOrder } from '../reference/derive/derive.account';
import { DeriveTrading } from '../reference/derive/derive.trading';

const market = {
  id: 'ETH-PERP',
  symbol: 'ETHUSDC',
  active: true,
  precision: { amount: 0.001, price: 0.01 },
  limits: { amount: { min: 0.01, max: 10_000 } },
} as Market;

/** Derive's documented trigger row; no field on it says reduce-only. */
const row = (label: string) =>
  ({
    order_id: 's-9',
    subaccount_id: 9,
    instrument_name: 'ETH-PERP',
    direction: 'sell',
    order_type: 'market',
    order_status: 'untriggered',
    time_in_force: 'gtc',
    amount: '0.5',
    filled_amount: '0',
    limit_price: '2744.01',
    label,
    trigger_type: 'stoploss',
    trigger_price_type: 'mark',
    trigger_price: '2800',
    last_update_timestamp: 1_796_221_963_877,
  }) as unknown as DeriveWireOrder;

const labelOf = (extra: Partial<PlaceOrderOpts>) => {
  const trading = new DeriveTrading({
    store: { orders: [], tickers: [{ symbol: 'ETHUSDC', mark: 3000, index: 3000 }] },
    subaccountId: () => 9,
    instrument: () => ({ maker_fee_rate: '0.0001', taker_fee_rate: '0.0003', base_fee: '0.01' }),
    bounds: () => [2940.004, 3059.996],
  } as never);
  const opts = { symbol: 'ETHUSDC', type: OrderType.StopLoss, side: OrderSide.Sell, amount: 0.5, triggerPrice: 2800 };
  const { params } = (
    trading as unknown as {
      build: (m: Market, o: PlaceOrderOpts, l: Set<string>) => { params: { label?: string; reduce_only?: true } };
    }
  ).build(market, { ...opts, ...extra } as PlaceOrderOpts, new Set());
  return params.label;
};

describe('Derive closing triggers (TEAL-1145)', () => {
  it.each([
    [{ reduceOnly: true }, 'tsro:', true, undefined],
    [{ close: true, clientOrderId: 'caller-9' }, 'tsro:caller-9', true, 'caller-9'],
    [{ reduceOnly: true, clientOrderId: 'x'.repeat(59) }, `tsro:${'x'.repeat(59)}`, true, 'x'.repeat(59)],
    [{ clientOrderId: 'x'.repeat(64) }, 'x'.repeat(64), false, 'x'.repeat(64)],
    [{}, undefined, false, undefined],
  ])('sends and reads back %j', (extra, label, reduceOnly, clientOrderId) => {
    expect(labelOf(extra)).toBe(label);
    const order = mapDeriveOrder(row(label ?? ''), market);
    expect(order).toMatchObject({ type: OrderType.StopLoss, reduceOnly });
    expect(order?.clientOrderId).toBe(clientOrderId);
  });

  it('refuses a closing trigger whose id leaves no room for the mark', () => {
    expect(() => labelOf({ reduceOnly: true, clientOrderId: 'x'.repeat(60) })).toThrow('at most 59 bytes');
  });

  it('leaves the same prefix alone on an order that is not a trigger', () => {
    const limit = {
      ...row('tsro:x'),
      order_type: 'limit',
      order_status: 'open',
      trigger_type: null,
      trigger_price: null,
    };
    expect(mapDeriveOrder(limit as DeriveWireOrder, market)).toMatchObject({
      type: OrderType.Limit,
      reduceOnly: false,
      clientOrderId: 'tsro:x',
    });
  });

  it('never calls an unmarked trigger closing, and refuses a forged mark', () => {
    expect(mapDeriveOrder(row('other-tool'), market)).toMatchObject({ reduceOnly: false, clientOrderId: 'other-tool' });
    expect(() => labelOf({ clientOrderId: 'tsro:mine' })).toThrow('tsro:');
  });
});

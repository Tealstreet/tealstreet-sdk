import type { PlaceOrderOpts, Position } from '@tealstreet/safe-cex/src/types';

import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { vi } from 'vitest';

type Exchange = {
  store?: { positions?: readonly Pick<Position, 'symbol' | 'side'>[]; loaded?: { positionsComplete?: boolean } };
};

/** Makes a mock exchange's `placeOrder` fill: the position a reduce-only order closes leaves the store. */
export const fillCloses = <T extends Exchange>(exchange: T, orderIds: string[]): T =>
  Object.assign(exchange, {
    placeOrder: vi.fn(async (order: PlaceOrderOpts) => {
      const side = order.side === OrderSide.Sell ? PositionSide.Long : PositionSide.Short;
      if (order.reduceOnly && exchange.store) {
        exchange.store.positions = (exchange.store.positions ?? []).filter(
          (position) => position.symbol !== order.symbol || position.side !== side,
        );
        exchange.store.loaded = { ...exchange.store.loaded, positionsComplete: true };
      }
      return orderIds;
    }),
  });

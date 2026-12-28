import { OrderSide } from '@tealstreet/safe-cex/src/types';
import { describe, expect, it } from 'vitest';

import { isSpotBuy } from './spotBuy';

describe('isSpotBuy', () => {
  it('is true only for a buy on a market known to be Spot', () => {
    expect(isSpotBuy({ isSpot: true }, OrderSide.Buy)).toBe(true);
    expect(isSpotBuy({ isSpot: true }, OrderSide.Sell)).toBe(false);
    expect(isSpotBuy({ isSpot: false }, OrderSide.Buy)).toBe(false);
    expect(isSpotBuy({}, OrderSide.Buy)).toBe(false);
    expect(isSpotBuy(undefined, OrderSide.Buy)).toBe(false);
  });
});

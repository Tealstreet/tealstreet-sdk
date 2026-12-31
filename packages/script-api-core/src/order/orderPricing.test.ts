import type { ExchangeName, Market, PlaceOrderOpts } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';
import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { OrderSide, OrderType } from '@tealstreet/safe-cex/src/types';
import { venueUsesBaseAmountRails as publicVenueUsesBaseAmountRails } from '../index';

import {
  assertMinimumPrice,
  roundMarketCloseSize,
  roundOpeningSizeDown,
  roundOrderPrice,
  roundOrderSize,
  roundOrderSizeToNearest,
  sendableOrderSize,
  venueAutoDownsizesReduceOrders,
  venueUsesBaseAmountRails,
  venueSupportsInfinityStops,
} from './orderPricing';

const market = (over: Partial<Market> & { isSpot?: boolean } = {}): Market =>
  ({
    symbol: 'TEST',
    isSpot: false,
    precision: { price: 0.01, amount: 0.1 },
    ...over,
  }) as unknown as Market;

const VENUES = [...Object.keys(exchangeMetadata), undefined] as (ExchangeName | undefined)[];

describe('roundOrderSize', () => {
  it('rounds to nearest on a perp', () => {
    expect(roundOrderSize(1.06, market(), 'hyperliquid')).toBeCloseTo(1.1, 8);
    expect(roundOrderSize(1.04, market(), 'hyperliquid')).toBeCloseTo(1.0, 8);
  });

  // The venue AND market halves of shouldRoundSizeDown are both load-bearing:
  // one `hyperliquid` connection serves spot and perps.
  it('rounds DOWN only for hyperliquid spot', () => {
    expect(roundOrderSize(1.09, market({ isSpot: true }), 'hyperliquid')).toBeCloseTo(1.0, 8);
    expect(roundOrderSize(1.09, market({ isSpot: true }), 'hyperliquidspot')).toBeCloseTo(1.0, 8);
  });

  it('keeps hyperliquid PERPS on round-to-nearest', () => {
    expect(roundOrderSize(1.09, market({ isSpot: false }), 'hyperliquid')).toBeCloseTo(1.1, 8);
  });

  it('keeps other spot venues on round-to-nearest', () => {
    for (const venue of ['coinbase', 'backpack', 'kucoin', 'bybitspot']) {
      expect(roundOrderSize(1.09, market({ isSpot: true }), venue)).toBeCloseTo(1.1, 8);
    }
  });

  it('falls back to the default amount precision when the market has none', () => {
    const m = market({ precision: { price: 0.01, amount: 0 } });
    // 10dp, not 8: at 8dp a no-op passes too, since the input sits 1e-9 away.
    // A missing fallback yields NaN (roundToNearestMultiple(x, 0)).
    expect(roundOrderSize(1.123456789, m, 'bybit')).toBeCloseTo(1.12345679, 10);
  });

  it('rounds to nearest when the exchange name is unknown', () => {
    expect(roundOrderSize(1.09, market({ isSpot: true }), undefined)).toBeCloseTo(1.1, 8);
  });
});

describe('roundOpeningSizeDown', () => {
  // TEAL-1400: 150 DOGE on a venue with 100 DOGE per contract is 1.5 contracts, and one goes out.
  it('rounds down on every venue, on perps and spot', () => {
    for (const venue of VENUES) {
      if (venue === 'mexc') continue;
      for (const isSpot of [false, true]) {
        expect(roundOpeningSizeDown(1.09, market({ isSpot }), venue)).toBe(1);
      }
    }
    const doge = market({ contractSize: 100, precision: { price: 0.00001, amount: 100 } });
    expect(roundOpeningSizeDown(1.5, doge, 'mexc')).toBe(1);
  });

  it('never exceeds the entered size, for every venue, contract size and step, linear and inverse', () => {
    const wrong: string[] = [];
    for (const venue of VENUES) {
      for (const contractSize of [undefined, 0.0001, 0.01, 1, 10, 100, 1000]) {
        for (const isInverse of [false, true]) {
          if (venue === 'mexc' && (isInverse || contractSize === undefined)) continue;
          for (const step of [0.00001, 0.001, 0.1, 0.5, 1, 10]) {
            const amount = venue === 'mexc' ? step * (contractSize ?? 1) : step;
            const row = market({ contractSize, isInverse, precision: { price: 0.01, amount } });
            for (const lots of [0.4, 0.999, 1, 1.0001, 1.5, 2.9999, 3, 17.25, 1234.56]) {
              const entered = lots * step;
              const sent = roundOpeningSizeDown(entered, row, venue);
              const isRight = sent <= entered * (1 + 1e-12) && sent > entered - step;
              if (!isRight || roundOpeningSizeDown(sent, row, venue) !== sent) {
                wrong.push(`${venue} ${contractSize} ${isInverse} ${step}: ${entered} sent as ${sent}`);
              }
            }
          }
        }
      }
    }
    expect(wrong).toEqual([]);
  });

  it('keeps a size that float noise puts just off a step', () => {
    expect(roundOpeningSizeDown(0.1 + 0.2, market(), 'bybit')).toBe(0.3);
    expect(roundOpeningSizeDown(0.7 - 0.4, market(), 'bybit')).toBe(0.3);
    expect(roundOpeningSizeDown(0.29999999, market(), 'bybit')).toBe(0.2);
  });

  it('falls back to the default amount precision when the market has none', () => {
    const m = market({ precision: { price: 0.01, amount: 0 } });
    expect(roundOpeningSizeDown(1.123456789, m, 'bybit')).toBeCloseTo(1.12345678, 10);
  });
});

describe('sendableOrderSize', () => {
  it('rounds down only what can open or grow a position', () => {
    const size = (order: Partial<PlaceOrderOpts>) =>
      sendableOrderSize(1.09, { type: OrderType.Limit, ...order } as PlaceOrderOpts, market(), 'bybit');
    expect(size({})).toBe(1);
    expect(size({ type: OrderType.Market })).toBe(1);
    expect(size({ type: OrderType.Conditional })).toBe(1);
    expect(size({ reduceOnly: true })).toBe(1.1);
    expect(size({ close: true })).toBe(1.1);
    for (const type of [OrderType.StopLoss, OrderType.TakeProfit, OrderType.TrailingStopLoss]) {
      expect(size({ type })).toBe(1.1);
    }
  });

  it('rounds spot buy stops down like other buys', () => {
    // A little over one and a half steps of 0.1.
    const size = (type: OrderType, side: OrderSide, isSpot?: boolean) =>
      sendableOrderSize(0.16, { type, side } as PlaceOrderOpts, market({ isSpot }), 'bybitspot');
    for (const type of [OrderType.StopLoss, OrderType.TakeProfit, OrderType.TrailingStopLoss]) {
      expect(size(type, OrderSide.Buy, true)).toBe(0.1);
      expect(size(type, OrderSide.Sell, true)).toBe(0.2);
      expect(size(type, OrderSide.Buy)).toBe(0.2);
    }
  });

  it('keeps a linked stop loss and take profit to the nearest step', () => {
    const pair = { type: OrderType.Conditional, side: OrderSide.Sell, stopLoss: 90, takeProfit: 110 } as PlaceOrderOpts;
    expect(sendableOrderSize(0.16, pair, market({ isSpot: true }), 'okx')).toBe(0.2);
    expect(sendableOrderSize(0.16, { ...pair, triggerPrice: 100 }, market({ isSpot: true }), 'okx')).toBe(0.1);
  });

  it('rounds every spot order down but a stop or take profit that sells', () => {
    const size = (order: Partial<PlaceOrderOpts>, name = 'bybitspot') =>
      sendableOrderSize(1.09, order as PlaceOrderOpts, market({ isSpot: true }), name);
    for (const flags of [{}, { reduceOnly: true }, { close: true }]) {
      for (const type of [OrderType.Limit, OrderType.Market]) {
        expect(size({ type, side: OrderSide.Buy, ...flags })).toBe(1);
        expect(size({ type, side: OrderSide.Sell, ...flags })).toBe(1);
      }
      expect(size({ type: OrderType.StopLoss, side: OrderSide.Buy, ...flags })).toBe(1);
      expect(size({ type: OrderType.StopLoss, side: OrderSide.Sell, ...flags })).toBe(1.1);
      // Hyperliquid refuses a sell above the balance.
      expect(size({ type: OrderType.StopLoss, side: OrderSide.Sell, ...flags }, 'hyperliquid')).toBe(1);
    }
  });
});

describe('roundOrderPrice', () => {
  it('rounds to the price precision', () => {
    expect(roundOrderPrice(100.567, market())).toBeCloseTo(100.57, 8);
  });

  it('falls back to the default price precision when the market has none', () => {
    const m = market({ precision: { price: 0, amount: 0.1 } });
    expect(roundOrderPrice(100.567, m)).toBeCloseTo(100.57, 8);
  });
});

describe('roundOrderSizeToNearest', () => {
  // updateOrder must NOT inherit the placement round-down rule: truncating an
  // amend would silently shrink a resting order on hyperliquid spot.
  it('rounds to nearest even on hyperliquid spot', () => {
    expect(roundOrderSizeToNearest(1.09, market({ isSpot: true }))).toBeCloseTo(1.1, 8);
  });

  it('differs from roundOrderSize on exactly the round-down venues', () => {
    const spot = market({ isSpot: true });
    expect(roundOrderSize(1.09, spot, 'hyperliquid')).toBeCloseTo(1.0, 8);
    expect(roundOrderSizeToNearest(1.09, spot)).toBeCloseTo(1.1, 8);
  });
});

describe('roundMarketCloseSize', () => {
  it('rounds to nearest, ignoring the spot round-down rule', () => {
    expect(roundMarketCloseSize(1.09, market({ isSpot: true }))).toBeCloseTo(1.1, 8);
  });

  // Mirrors createMarketOrder: a residual position smaller than one lot step
  // must still be closable rather than collapsing to a zero-size order.
  it('falls back to the raw size when rounding collapses to zero', () => {
    expect(roundMarketCloseSize(0.04, market({ precision: { price: 0.01, amount: 0.1 } }))).toBe(0.04);
  });
});

describe('venueAutoDownsizesReduceOrders', () => {
  it('is true on the venues that auto-downsize', () => {
    expect(venueAutoDownsizesReduceOrders('hyperliquid' as ExchangeName)).toBe(true);
  });

  it('is false on a venue that does not', () => {
    expect(venueAutoDownsizesReduceOrders('binance' as ExchangeName)).toBe(false);
  });

  it('answers false for an UNKNOWN venue rather than throwing', () => {
    // It runs on every reduce-only write, so throwing here failed the write
    // instead of skipping an optimisation. Note this is the opposite default
    // from `venueSupportsInfinityStops`, which must refuse what it cannot
    // confirm — see the comment on both.
    expect(() => venueAutoDownsizesReduceOrders('not-a-venue' as ExchangeName)).not.toThrow();
    expect(venueAutoDownsizesReduceOrders('not-a-venue' as ExchangeName)).toBe(false);
    expect(() => venueSupportsInfinityStops('not-a-venue' as ExchangeName)).toThrow();
  });
});

describe('assertMinimumPrice', () => {
  it('refuses a price under the venue minimum and names it', () => {
    const m = market({ limits: { price: { min: 5 } } } as Partial<Market>);
    expect(() => assertMinimumPrice(4, m)).toThrow('below the minimum 5');
    expect(() => assertMinimumPrice(5, m)).not.toThrow();
  });

  it('passes any price on a market with no minimum', () => {
    expect(() => assertMinimumPrice(0.0001, market({ limits: {} } as Partial<Market>))).not.toThrow();
  });
});

describe('venueUsesBaseAmountRails', () => {
  it.each([
    ['mexc', true],
    ['binance', false],
    ['binancespot', false],
    ['bybit', false],
    ['bitgetinverse', false],
    ['okx', false],
    ['bitgetusdc', false],
    ['blofin', false],
    ['kucoin', false],
    ['hyperliquid', false],
    ['hyperliquidspot', false],
    ['woo', false],
    ['coinbase', false],
    ['phemex', false],
    ['not-a-venue', false],
    [undefined, false],
  ] as const)('reports base amount rails for %s as %s', (venue, expected) => {
    expect(venueUsesBaseAmountRails(venue)).toBe(expected);
    expect(publicVenueUsesBaseAmountRails(venue)).toBe(expected);
  });

  it('exports the same policy from the public entry and order-pricing module', () => {
    expect(publicVenueUsesBaseAmountRails).toBe(venueUsesBaseAmountRails);
  });
});

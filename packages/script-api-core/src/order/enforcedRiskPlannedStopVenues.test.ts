import type { ExchangeName } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { autoStopPlacesBeforeCancel } from './enforcedRiskAutoStopVenues';
import {
  attachedStopHeldBy,
  attachesStopOnResting,
  entryStopRefusedOn,
  isCoinbaseDrbPerp,
  marketEntryStopLimit,
  partialStopMinimum,
  placesRealStopWhileFlat,
} from './enforcedRiskPlannedStopVenues';

const VENUES = Object.keys(exchangeMetadata) as ExchangeName[];

describe('the stop the gate names rides a resting entry only where TEAL-478 measured it atomic and order-scoped', () => {
  it('admits exactly the measured venues, and a trigger entry on Bybit linear only', () => {
    const admitted = VENUES.flatMap((venue) =>
      (['limit', 'trigger'] as const)
        .filter((kind) => attachesStopOnResting(venue, kind === 'trigger'))
        .map((kind) => `${venue}:${kind}`),
    ).sort();
    expect(admitted).toEqual(
      [
        ...['bitunix', 'blofin', 'bybit', 'bybitinverse', 'hyperliquid', 'kucoin', 'lighter', 'mexc'].map(
          (venue) => `${venue}:limit`,
        ),
        'bybit:trigger',
      ].sort(),
    );
  });

  it.each(['bybitdemo', 'phemex', 'hyrotrader', 'bitget', 'apexomni', 'binance', 'okx'])(
    '%s is not admitted',
    (venue) => {
      expect(attachesStopOnResting(venue, false)).toBe(false);
      expect(attachesStopOnResting(venue, true)).toBe(false);
    },
  );

  it.each(['', 'notavenue', '__proto__', 'constructor', 'toString', 'HYPERLIQUID'])(
    'an unknown name (%j) is never admitted',
    (venue) => {
      expect(attachesStopOnResting(venue, false)).toBe(false);
      expect(attachesStopOnResting(venue, true)).toBe(false);
    },
  );
});

describe("auto stop loss moves a resting entry's attached stop only where that is proven (TEAL-1004)", () => {
  it('holds every other venue whose resting entries carry one', () => {
    const movable = VENUES.filter((venue) => attachesStopOnResting(venue, false) && !attachedStopHeldBy(venue));
    expect(movable.sort()).toEqual(['bybit', 'bybitinverse']);
  });

  it('says why for exactly the held venues', () => {
    const held = VENUES.flatMap((venue) => (attachedStopHeldBy(venue) ? [[venue, attachedStopHeldBy(venue)]] : []));
    expect(Object.fromEntries(held)).toEqual({
      hyperliquid: 'attachedStop',
      bitrue: 'attachedStop',
      coinbase: 'attachedStop',
      lighter: 'attachedStop',
      mexc: 'attachedStopUnread',
      bitunix: 'attachedStopUnread',
      blofin: 'attachedStopUnread',
      kucoin: 'attachedStopUnread',
    });
  });

  it('holds every venue that places a new stop before cancelling the old', () => {
    for (const venue of VENUES.filter(autoStopPlacesBeforeCancel))
      expect(attachedStopHeldBy(venue)).toBe('attachedStop');
  });

  it.each([undefined, '', 'notavenue', '__proto__', 'constructor'])('an unknown name (%j) is not held', (venue) => {
    expect(attachedStopHeldBy(venue)).toBeUndefined();
  });
});

describe('a stop placed while flat stays planned until a venue is proven to hold a real one (Q8)', () => {
  it.each(VENUES)('%s holds it as planned', (venue) => {
    expect(placesRealStopWhileFlat(venue)).toBe(false);
  });

  it.each(['', 'notavenue', '__proto__', 'constructor'])('an unknown name (%j) holds it as planned', (venue) => {
    expect(placesRealStopWhileFlat(venue)).toBe(false);
  });
});

describe('entries the engine refuses when they carry a stop (TEAL-1038)', () => {
  const market = (id: string, symbol = id) => ({
    id,
    symbol,
    limits: { amount: { min: 1, max: 100 }, leverage: { min: 1, max: 10 } },
  });
  const BTC = market('BTCUSDT');

  it('names exactly the venues whose builder refuses one', () => {
    const refused = VENUES.flatMap((venue) => {
      const { resting, market: atMarket } = entryStopRefusedOn(venue, BTC);
      return resting || atMarket ? [[venue, [resting && 'resting', atMarket && 'market'].filter(Boolean)]] : [];
    });
    expect(Object.fromEntries(refused)).toEqual({
      cryptocom: ['resting', 'market'],
      derive: ['resting', 'market'],
      txflow: ['resting', 'market'],
      polymarket: ['resting', 'market'],
      coinbase: ['resting', 'market'],
      kraken: ['market'],
    });
  });

  it("takes the stop on Coinbase's DRB perps only, by either name", () => {
    for (const drb of [market('BTC-PERP-INTX'), market('x', 'BTC_USDC-PERPETUAL')]) {
      expect(isCoinbaseDrbPerp(drb)).toBe(true);
      expect(entryStopRefusedOn('coinbase', drb)).toEqual({ resting: false, market: false });
      expect(marketEntryStopLimit('coinbase', drb)).toBe(Infinity);
    }
    expect(isCoinbaseDrbPerp(market('BIT-29JAN27-CDE'))).toBe(false);
    expect(marketEntryStopLimit('coinbase', market('BIT-29JAN27-CDE'))).toBe(0);
  });

  it('bounds a market entry at 0 where none is taken, and at the largest order on ApeX', () => {
    for (const venue of ['kraken', 'cryptocom', 'derive', 'txflow', 'polymarket'])
      expect(marketEntryStopLimit(venue, BTC)).toBe(0);
    expect(marketEntryStopLimit('apexomni', BTC)).toBe(100);
    expect(marketEntryStopLimit('bybit', BTC)).toBe(Infinity);
  });

  it.each([undefined, '', 'notavenue', '__proto__', 'constructor'])('an unknown name (%j) refuses none', (venue) => {
    expect(entryStopRefusedOn(venue, BTC)).toEqual({ resting: false, market: false });
    expect(marketEntryStopLimit(venue, BTC)).toBe(Infinity);
  });
});

describe('what a partial stop loss must be worth at its trigger (TEAL-1424)', () => {
  it('is known for Hyperliquid alone, and higher where price falls to the trigger', () => {
    expect(VENUES.filter((venue) => partialStopMinimum(venue) !== undefined)).toEqual(['hyperliquid']);
    expect(partialStopMinimum('hyperliquid')).toEqual({ long: 11.12, short: 10.1 });
    expect(partialStopMinimum(undefined)).toBeUndefined();
  });
});

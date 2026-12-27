import type { ExchangeName } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { autoStopPlacesBeforeCancel } from './enforcedRiskAutoStopVenues';
import {
  attachedStopHeldBy,
  attachesStopOnResting,
  movesUnfilledEntryStop,
  placesRealStopWhileFlat,
} from './enforcedRiskPlannedStopVenues';

const VENUES = Object.keys(exchangeMetadata) as ExchangeName[];

describe('the stop the gate names rides a resting entry only where TEAL-478 measured it atomic and order-scoped', () => {
  it('admits exactly the measured venues, resting limits only', () => {
    const admitted = VENUES.flatMap((venue) =>
      (['limit', 'trigger'] as const)
        .filter((kind) => attachesStopOnResting(venue, kind === 'trigger'))
        .map((kind) => `${venue}:${kind}`),
    ).sort();
    expect(admitted).toEqual(
      ['bitunix', 'blofin', 'bybit', 'bybitinverse', 'hyperliquid', 'kucoin', 'lighter', 'mexc'].map(
        (venue) => `${venue}:limit`,
      ),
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

  it('lets only BloFin move the stop of an entry nothing has filled, and still lists it as held (TEAL-1075)', () => {
    expect(VENUES.filter(movesUnfilledEntryStop)).toEqual(['blofin']);
    expect(attachedStopHeldBy('blofin')).toBe('attachedStopUnread');
    for (const name of [undefined, '', 'constructor']) expect(movesUnfilledEntryStop(name)).toBe(false);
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

import type { ExchangeName } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { exchangeMetadata } from '@tealstreet/safe-cex/src/exchangeMetadata';
import { attachesStopOnResting, placesRealStopWhileFlat } from './enforcedRiskPlannedStopVenues';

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

describe('a stop placed while flat stays planned until a venue is proven to hold a real one (Q8)', () => {
  it.each(VENUES)('%s holds it as planned', (venue) => {
    expect(placesRealStopWhileFlat(venue)).toBe(false);
  });

  it.each(['', 'notavenue', '__proto__', 'constructor'])('an unknown name (%j) holds it as planned', (venue) => {
    expect(placesRealStopWhileFlat(venue)).toBe(false);
  });
});

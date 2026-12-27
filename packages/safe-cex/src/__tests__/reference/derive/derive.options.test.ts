import { describe, expect, it } from 'vitest';

import type { DeriveSlimTicker } from './derive.types';

import tape from '../../../../../../sdk-rs/venues/derive/tests/fixtures/mainnet-options.json';
import { emptyDeriveTicker, mapDeriveOptionMarket, mapDeriveOptionTicker } from './derive.public';

describe('Derive mainnet option replay reference', () => {
  it('projects the same catalogue, per-expiry snapshots and live quote as the Rust replay', () => {
    const markets = tape.instruments.map((instrument) => {
      const market = mapDeriveOptionMarket(instrument);
      if (!market?.option) throw new Error(`Missing terms for ${instrument.instrument_name}`);
      return { ...market, option: market.option };
    });
    for (const key of Object.keys(tape.snapshots) as (keyof typeof tape.snapshots)[]) {
      const tickers: Record<string, DeriveSlimTicker> = tape.snapshots[key].result.tickers;
      const rows = markets
        .flatMap((market) => {
          const row = tickers[market.id];
          return row ? [{ market, ticker: mapDeriveOptionTicker(emptyDeriveTicker(market), row) }] : [];
        })
        .sort(
          (a, b) =>
            a.market.option.strike - b.market.option.strike ||
            a.market.option.right.localeCompare(b.market.option.right),
        );
      expect(rows).toEqual(tape.expected.snapshots[key]);
    }

    const { channel, data } = tape.notification.params;
    const market = markets.find(({ id }) => channel === `ticker_slim.${id}.1000`);
    if (!market) throw new Error('Unknown streamed market');
    expect(mapDeriveOptionTicker(emptyDeriveTicker(market), data.instrument_ticker)).toEqual(tape.expected.ticker);
  });

  it('uses option details even when the instrument name cannot be parsed', () => {
    const row = tape.instruments[0];
    expect(mapDeriveOptionMarket({ ...row, instrument_name: 'venue-defined-id' })?.option).toMatchObject({
      underlying: 'ETH',
      strike: 1200,
      right: 'call',
      expiry: row.option_details.expiry * 1000,
    });
  });
});

import type { ExchangeName } from '../types';
import type { MarketFacts } from './symbolResolver';

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { describe, expect, it } from 'vitest';

import { fromBinance, toBinance } from './symbolConverter';
import { baseQuote, isResolveRefusal, resolveMarket, tradingViewSymbol } from './symbolResolver';

// The fixture is owned by the Rust module (sdk-rs/symbols/src/resolver.rs) and
// runs there too (tests/symbol_resolution.rs). A row that fails here and passes there is drift.
const fixture = JSON.parse(
  readFileSync(resolve(__dirname, '../../../../sdk-rs/symbols/tests/fixtures/symbol-resolution.json'), 'utf8'),
);

type Row = Record<string, any> & { exchange: ExchangeName };
const rows = (key: string): Row[] => {
  expect(fixture[key].length).toBeGreaterThan(0);
  return fixture[key];
};

describe('symbol resolution fixture (TS parity of safe-cex-types)', () => {
  it('venue to canonical', () => {
    for (const row of rows('venueToCanonical')) {
      expect(toBinance(row.symbol, row.exchange), JSON.stringify(row)).toBe(row.canonical);
    }
  });

  it('canonical to venue', () => {
    for (const row of rows('canonicalToVenue')) {
      expect(fromBinance(row.canonical, row.exchange), JSON.stringify(row)).toBe(row.symbol);
    }
  });

  it('base and quote', () => {
    for (const row of rows('baseQuote')) {
      expect(baseQuote(row.symbol, row.exchange ?? undefined), JSON.stringify(row)).toEqual({
        base: row.base,
        quote: row.quote,
      });
    }
  });

  it('TradingView symbols', () => {
    for (const row of rows('tradingViewSymbol')) {
      expect(tradingViewSymbol(row.exchange, row.market), JSON.stringify(row)).toBe(row.tv);
    }
  });

  it('resolves inputs to an account market', () => {
    for (const row of rows('resolve')) {
      const markets: MarketFacts[] = fixture.marketSets[row.markets];
      const outcome = resolveMarket(row.input, row.exchange, markets, row.defaultQuote);
      const refusal = isResolveRefusal(outcome) ? outcome : null;
      const hit = isResolveRefusal(outcome) ? null : outcome;
      // A null `symbol` without `refused` is a no-match; each refusal names what it refused.
      const refused = row.refused ?? (row.symbol === null ? 'noMatch' : null);
      expect(
        refusal,
        JSON.stringify(row),
      ).toEqual(
        refused === null
          ? null
          : refused === 'unknownExchange'
            ? { refused, exchange: row.exchange }
            : { refused, input: row.input },
      );
      expect(hit && markets[hit.index].symbol, JSON.stringify(row)).toBe(row.symbol);
      expect(hit?.step ?? null, JSON.stringify(row)).toBe(row.step);
      if (row.id) expect(hit && markets[hit.index].id, JSON.stringify(row)).toBe(row.id);
    }
  });
});

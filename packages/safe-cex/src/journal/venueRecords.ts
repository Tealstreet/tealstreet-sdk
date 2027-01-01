import type { HistoricalOrder, Market } from '../types';
import type { PositionRecord } from './position.types';

import { copyHistoryCompleteness, withHistoryCompleteness } from '../historyCompleteness';
import { multiply } from '../utils/safe-math';
import { mapBitunixPositionHistory } from './bitunix.position-adapter';
import { mapBlofinPositionHistory } from './blofin.position-adapter';
import { mapOkxPositionHistory } from './okx.position-adapter';
import { wooOrdersToPositionRecords } from './woo.position-adapter';

/** Engine `positionHistory` values served here. Fills-folded venues use `buildFoldedPositionRecords`. */
const VENUE_POSITION_HISTORIES = ['okx', 'blofin', 'bitunix', 'wooOrders'] as const;
export type VenuePositionHistory = (typeof VENUE_POSITION_HISTORIES)[number];

export const isVenuePositionHistory = (value: unknown): value is VenuePositionHistory =>
  (VENUE_POSITION_HISTORIES as readonly unknown[]).includes(value);

const WOO_DEFAULT_RANGE_MS = 30 * 24 * 60 * 60 * 1000;

type Range = { from?: number; to?: number };

/** Raw reads. A failed read must throw: an under-counted history must never look complete. */
export type VenueHistoryReader = {
  fetchClosedPositions: (range: Range) => Promise<Array<Record<string, unknown>>>;
  fetchHistoricalOrders: (range: { from: number; to: number }) => Promise<HistoricalOrder[]>;
};

export type VenueRecordsOptions = Range & {
  readonly account: string;
  /** Read after the rows arrive, so pass the live store rather than a copy. */
  readonly markets: {
    readonly marketsById: Readonly<Record<string, Market | undefined>>;
    readonly marketsBySymbol: Readonly<Record<string, Market | undefined>>;
  };
  readonly now: () => number;
};

/**
 * Closed positions from the venue's own closed rows (`reported`), or WOO's order axis (`derived`).
 * Shared by the engine class and DELEGATED clients, which have raw hosted reads but no engine.
 */
export const buildVenuePositionRecords = async (
  history: VenuePositionHistory,
  reader: VenueHistoryReader,
  { account, from, to, markets, now }: VenueRecordsOptions,
): Promise<PositionRecord[]> => {
  const settleCurrencyOf = (symbol: string) => markets.marketsBySymbol[symbol]?.quote || 'USDT';

  if (history === 'wooOrders') {
    const end = to ?? now();
    const start = from ?? end - WOO_DEFAULT_RANGE_MS;
    const orders = await reader.fetchHistoricalOrders({ from: start, to: end });
    const records = wooOrdersToPositionRecords(orders, {
      account,
      from: start,
      resolveSettleCurrency: settleCurrencyOf,
    });
    return copyHistoryCompleteness(orders, records);
  }

  const rows = await reader.fetchClosedPositions({ from, to });
  const byInstrument = {
    account,
    resolveSymbol: (instId: string) => markets.marketsById[instId]?.symbol,
    resolveSettleCurrency: (instId: string) => markets.marketsById[instId]?.quote,
  };
  const records: PositionRecord[] = [];
  let unresolvedMarket = false;
  for (const row of rows) {
    let record: PositionRecord | null = null;
    switch (history) {
      case 'okx': {
        const market = markets.marketsById[String(row.instId ?? '')];
        if (!market) {
          unresolvedMarket = true;
          break;
        }
        // Inverse rows need a reference price at the close, which the row lacks, so they are skipped.
        if (market.isInverse) break;
        record = mapOkxPositionHistory(row, {
          ...byInstrument,
          toBase: (contracts) => multiply(contracts, market.contractSize || 1),
        });
        break;
      }
      case 'blofin':
        record = mapBlofinPositionHistory(row, byInstrument);
        break;
      case 'bitunix':
        record = mapBitunixPositionHistory(row, { account, resolveSettleCurrency: settleCurrencyOf });
        break;
    }
    if (record) records.push(record);
  }
  if (unresolvedMarket) withHistoryCompleteness(records, { incomplete: true, reason: 'coverageGap' });
  return copyHistoryCompleteness(rows, records);
};

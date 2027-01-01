import type { HistoricalOrder, Market } from '../types';
import type { VenueHistoryReader, VenuePositionHistory } from './venueRecords';

import { describe, expect, it, vi } from 'vitest';

import { historyCompletenessOf, withHistoryCompleteness } from '../historyCompleteness';
import { OrderSide, OrderStatus, OrderType } from '../types';
import { buildVenuePositionRecords, isVenuePositionHistory } from './venueRecords';

const NOW = 1_700_000_000_000;
const DAY = 24 * 60 * 60 * 1000;

const market = (id: string, over: Partial<Market> = {}) =>
  ({ id, symbol: 'BTCUSDT', quote: 'USDT', contractSize: 0.01, ...over }) as Market;

const storeOf = (...markets: Market[]) => ({
  marketsById: Object.fromEntries(markets.map((row) => [row.id, row])),
  marketsBySymbol: Object.fromEntries(markets.map((row) => [row.symbol, row])),
});

const okxRow = {
  instId: 'BTC-USDT-SWAP',
  direction: 'long',
  closeTotalPos: '3',
  openMaxPos: '4',
  openAvgPx: '40000',
  closeAvgPx: '41000',
  realizedPnl: '1.5',
  fee: '-0.1',
  fundingFee: '0',
  cTime: '1709000000000',
  uTime: '1709500000000',
  type: '2',
};
const blofinRow = {
  historyId: '7',
  instId: 'BTC-USDT',
  positionSide: 'long',
  openAveragePrice: '60000',
  closeAveragePrice: '61000',
  closePositions: '1',
  realizedPnl: '10',
  fee: '-0.1',
  createTime: '1700000000000',
  updateTime: '1700000001000',
};
const bitunixRow = {
  positionId: 'p1',
  symbol: 'BTCUSDT',
  side: 'BUY',
  qty: '0.5',
  maxQty: '0.5',
  entryPrice: '60000',
  closePrice: '61000',
  fee: '1.2',
  funding: '0',
  realizedPNL: '498.8',
  positionMode: 'ONE_WAY',
  ctime: '1700000000000',
  mtime: '1700000500000',
};

const build = (
  history: VenuePositionHistory,
  reader: Partial<VenueHistoryReader>,
  markets: ReturnType<typeof storeOf>,
  range: { from?: number; to?: number } = { from: 1, to: 2 },
) => {
  const refuse = (name: string) => async () => {
    throw new Error(`unexpected ${name}`);
  };
  return buildVenuePositionRecords(
    history,
    {
      fetchClosedPositions: refuse('fetchClosedPositions'),
      fetchHistoricalOrders: refuse('fetchHistoricalOrders'),
      ...reader,
    },
    { account: 'acct', markets, now: () => NOW, ...range },
  );
};

describe('buildVenuePositionRecords', () => {
  it.each([
    ['okx', okxRow, 'BTC-USDT-SWAP', { closedSize: 0.03, maxSize: 0.04, realizedPnl: 1.6 }],
    // BloFin and Bitunix report base units: the market's contract size must not be applied.
    ['blofin', blofinRow, 'BTC-USDT', { closedSize: 1, realizedPnl: 10.1 }],
    ['bitunix', bitunixRow, 'BTCUSDT', { closedSize: 0.5, realizedPnl: 500 }],
  ] as const)('%s keeps the venue row as reported', async (history, row, id, expected) => {
    const fetchClosedPositions = vi.fn(async () => [row]);
    const records = await build(history, { fetchClosedPositions }, storeOf(market(id)));
    expect(fetchClosedPositions).toHaveBeenCalledWith({ from: 1, to: 2 });
    expect(records).toHaveLength(1);
    expect(records[0]).toMatchObject({
      account: 'acct',
      symbol: 'BTCUSDT',
      settleCurrency: 'USDT',
      provenance: 'reported',
      sourceAxis: 'closed-positions',
    });
    for (const [field, value] of Object.entries(expected))
      expect(records[0][field as 'closedSize']).toBeCloseTo(value, 10);
    expect(historyCompletenessOf(records)).toBeUndefined();
  });

  it('looks markets up after the rows arrive', async () => {
    const live = storeOf();
    const fetchClosedPositions = async () => {
      Object.assign(live, storeOf(market('BTC-USDT-SWAP')));
      return [okxRow];
    };
    await expect(build('okx', { fetchClosedPositions }, live)).resolves.toHaveLength(1);
  });

  it('marks an OKX row without a market as a gap, and skips inverse rows without one', async () => {
    const inverse = market('BTC-USD-SWAP', { symbol: 'BTCUSD', quote: 'USD', isInverse: true });
    const read = (instId: string) => ({ fetchClosedPositions: async () => [{ ...okxRow, instId }] });
    const missing = await build('okx', read('GONE-USDT-SWAP'), storeOf(inverse));
    expect(missing).toEqual([]);
    expect(historyCompletenessOf(missing)).toEqual({ incomplete: true, reason: 'coverageGap' });
    const skipped = await build('okx', read('BTC-USD-SWAP'), storeOf(inverse));
    expect(skipped).toEqual([]);
    expect(historyCompletenessOf(skipped)).toBeUndefined();
  });

  it.each(['okx', 'blofin', 'bitunix'] as const)(
    '%s carries a partial read through and throws a failed one',
    async (history) => {
      const partial = await build(
        history,
        { fetchClosedPositions: async () => withHistoryCompleteness([], { incomplete: true, reason: 'pageFull' }) },
        storeOf(),
      );
      expect(historyCompletenessOf(partial)).toEqual({ incomplete: true, reason: 'pageFull' });
      const failed = { fetchClosedPositions: () => Promise.reject(new Error('down')) };
      await expect(build(history, failed, storeOf())).rejects.toThrow('down');
    },
  );

  it('folds WOO orders as derived, over thirty days by default, keeping completeness', async () => {
    const order = (id: string, side: OrderSide, averagePrice: number, at: number, realizedPnl: number) =>
      ({
        id,
        symbol: 'ETHUSDT',
        side,
        type: OrderType.Limit,
        status: OrderStatus.Closed,
        averagePrice,
        filled: 1,
        positionSide: 'both',
        updatedTime: at,
        realizedPnl,
        fees: 0.1,
        feeAsset: 'USDT',
      }) as HistoricalOrder;
    const orders = withHistoryCompleteness(
      [order('1', OrderSide.Buy, 100, NOW - 2 * DAY, 0), order('2', OrderSide.Sell, 110, NOW - DAY, 10)],
      { incomplete: true, reason: 'pageFull' },
    );
    const fetchHistoricalOrders = vi.fn(async () => orders);
    const records = await build('wooOrders', { fetchHistoricalOrders }, storeOf(), {});
    expect(fetchHistoricalOrders).toHaveBeenCalledWith({ from: NOW - 30 * DAY, to: NOW });
    expect(records).toHaveLength(1);
    expect(records[0]).toMatchObject({ realizedPnl: 10, provenance: 'derived', sourceAxis: 'orders' });
    expect(historyCompletenessOf(records)).toEqual({ incomplete: true, reason: 'pageFull' });
  });
});

it('serves only the venues mapped here', () => {
  const all = [
    'unsupported',
    'fillsAccount',
    'fillsSymbol',
    'bybit',
    'okx',
    'blofin',
    'wooOrders',
    'bitunix',
    'bybitLifecycles',
  ];
  expect(all.filter(isVenuePositionHistory)).toEqual(['okx', 'blofin', 'wooOrders', 'bitunix']);
});

import type { ExchangeName, Market } from '../../types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { ExchangeError } from '@tealstreet/safe-cex-wasm/host';
import { RustEngineExchange } from '../../exchanges/rust/rust.exchange';
import { historyCompletenessOf, withHistoryCompleteness } from '../../historyCompleteness';
import { mapBitunixPositionHistory } from '../../journal/bitunix.position-adapter';
import { mapBlofinPositionHistory } from '../../journal/blofin.position-adapter';
import { mapOkxPositionHistory } from '../../journal/okx.position-adapter';
import { FrameStore } from '../../store/frameStore';
import { LogSeverity, PositionSide } from '../../types';
import { nativeFixture } from '../cutover/nativeFixture';
import { adoptEngineCapabilities } from '../fixtures/engineCapabilities';
import { BitunixExchange } from '../reference/bitunix/bitunix.exchange';

vi.mock('../../exchanges/rust/betaVenues', async (importOriginal) => {
  const { retainedRustPolicy } = await import('../reference/retainedRustPolicy');
  return retainedRustPolicy(await importOriginal<typeof import('../../exchanges/rust/betaVenues')>());
});

type Command = (command: Record<string, unknown>, options?: { report?: boolean }) => Promise<unknown>;

const exchanges: RustEngineExchange[] = [];
afterEach(() => {
  for (const exchange of exchanges.splice(0)) exchange.dispose();
});

const make = (name: ExchangeName, responses: Record<string, unknown>) => {
  const exchange = new RustEngineExchange(name, { key: 'k', secret: 's', passphrase: 'p' }, new FrameStore());
  exchanges.push(exchange);
  adoptEngineCapabilities(exchange);
  const command = vi.spyOn(exchange as unknown as { command: Command }, 'command').mockImplementation(async (c) => {
    const response = responses[String(c.op)] ?? [];
    if (response instanceof Error) throw response;
    return response;
  });
  return { exchange, command };
};

const market = (overrides: Partial<Market>): Market =>
  ({
    reduceOnlyMarket: false,
    id: 'BTC-USDT-SWAP',
    symbol: 'BTCUSDT',
    base: 'BTC',
    quote: 'USDT',
    active: true,
    precision: { amount: 0.01, price: 0.1 },
    limits: { amount: { min: 0.01, max: 1000 }, leverage: { min: 1, max: 100 } },
    contractSize: 0.01,
    ...overrides,
  }) satisfies Market;

const BITUNIX_ROWS = [
  {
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
    leverage: '10',
    marginMode: 'CROSS',
    positionMode: 'ONE_WAY',
    ctime: '1700000000000',
    mtime: '1700000500000',
  },
  {
    positionId: 'p2',
    symbol: 'ETHUSDT',
    side: 'SELL',
    qty: '2',
    maxQty: '3',
    entryPrice: '2000',
    closePrice: '1990',
    fee: '0.4',
    funding: '-0.1',
    realizedPNL: '19.6',
    leverage: '5',
    marginMode: 'ISOLATION',
    positionMode: 'HEDGE',
    ctime: '1700001000000',
    mtime: '1700002000000',
  },
];

/** The TS venue over the same raw rows: its pager is the only thing replaced. */
const tsBitunix = (rows: Array<Record<string, unknown>>) => {
  const exchange = new BitunixExchange(
    'bitunix',
    { key: 'k', secret: 's', tuning: { consoleLogging: false } },
    new FrameStore(),
  );
  vi.spyOn(
    exchange as unknown as { fetchBitunixHistoryPages: () => Promise<unknown> },
    'fetchBitunixHistoryPages',
  ).mockResolvedValue(rows);
  return exchange;
};

type Fold = { foldClosedPositionRecords: (...args: unknown[]) => Promise<unknown[]> };

describe('Rust journal paths follow the TS venue declarations', () => {
  const close = (orderId: string, at: number, entry = 100) => ({
    symbol: 'BTCUSDT',
    orderId,
    side: 'Sell',
    closedSize: '1',
    avgEntryPrice: String(entry),
    avgExitPrice: String(entry + 10),
    closedPnl: '10',
    openFee: '0',
    closeFee: '0',
    createdTime: String(at),
    updatedTime: String(at),
  });
  const fill = (id: string, at: number, side: 'buy' | 'sell', orderId = id, price = side === 'sell' ? 110 : 100) => ({
    id,
    orderId,
    symbol: 'BTCUSDT',
    timestamp: at / 1000,
    side,
    price,
    qty: 1,
  });

  const positionEvidence = (
    source: readonly { id: string; timestamp: number; qty: number }[],
    sizes: readonly number[],
    cashFlows: readonly number[],
  ) =>
    source.map((item, index) => ({
      tradeId: item.id,
      positionAfter: String(sizes[index]),
      executionQuantity: String(item.qty),
      symbol: 'BTCUSDT',
      timestamp: item.timestamp * 1000,
      tradeCashFlow: String(cashFlows[index]),
      income: cashFlows[index],
      incomeType: cashFlows[index] === 0 ? 'OTHER' : 'REALIZED_PNL',
      category: cashFlows[index] === 0 ? 'other' : 'realized_pnl',
      asset: 'USDT',
      tranId: `${item.id}:source`,
    }));

  it.each([5, -5, 0])('TEAL-7 Y2 removes signed funding %s from native net PnL', async (funding) => {
    const fills = [
      { ...fill('fund-open', 1000, 'buy', 'open'), commission: 0.4, commissionAsset: 'USDT' },
      { ...fill('fund-close', 4000, 'sell', 'close'), commission: 0.6, commissionAsset: 'USDT' },
    ];
    const rows = [{ ...close('close', 4000), closedPnl: String(10 - 1 + funding), openFee: '0.4', closeFee: '0.6' }];
    const [opened, closed] = positionEvidence(fills, [1, 0], [0, 10]);
    const income = [
      { ...opened, income: -0.4, incomeType: 'COMMISSION', category: 'commission', tradeCashFlow: '0' },
      { ...closed, tradeCashFlow: '10' },
      {
        ...closed,
        income: -0.6,
        incomeType: 'COMMISSION',
        category: 'commission',
        tranId: 'fund-close:fee',
        tradeCashFlow: '10',
      },
      ...(funding === 0
        ? []
        : [
            {
              symbol: 'BTCUSDT',
              asset: 'USDT',
              category: 'funding',
              incomeType: 'FUNDING_FEE',
              income: funding,
              timestamp: 2000,
              tranId: 'native-funding',
            },
          ]),
    ];
    const { exchange, command } = make('bybit', {
      fetchClosedPositions: rows,
      fetchOrderHistory: [
        { id: 'open', positionSide: 'both' },
        { id: 'close', positionSide: 'both' },
      ],
      fetchFills: fills,
      fetchIncome: income,
    });
    const records = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1000, to: 5000 });
    expect(records).toHaveLength(1);
    expect(records[0]).toMatchObject({ realizedPnl: 10, fees: 1, funding, fundingAttributed: true, openedAt: 1000 });
    expect(command.mock.calls.every(([input]) => String(input.op).startsWith('fetch'))).toBe(true);
  });

  it.each([
    'missing cash flow',
    'conflicting cash flow',
    'missing fee',
    'empty fee',
    'wrong currency',
    'identity mismatch',
  ])('TEAL-7 Y2 shows the close alone on %s instead of inventing financial context', async (problem) => {
    const fills = [fill('open', 1000, 'buy'), fill('close', 4000, 'sell')];
    const nativeClose: Record<string, unknown> = {
      ...close('close', 4000),
      closedPnl: '14',
      openFee: '0.4',
      closeFee: '0.6',
    };
    const income = positionEvidence(fills, [1, 0], [0, 10]);
    if (problem === 'missing cash flow') income[1].tradeCashFlow = '';
    if (problem === 'conflicting cash flow')
      income.push({ ...income[1], tradeCashFlow: '11', tranId: 'conflicting-source' });
    if (problem === 'missing fee') delete nativeClose.openFee;
    if (problem === 'empty fee') nativeClose.openFee = '';
    if (problem === 'wrong currency') income[1].asset = 'BTC';
    if (problem === 'identity mismatch') nativeClose.closedPnl = '999';
    const funding = {
      symbol: 'BTCUSDT',
      asset: 'USDT',
      category: 'funding',
      incomeType: 'FUNDING_FEE',
      income: 5,
      timestamp: 2000,
      tranId: 'funding',
    };
    const { exchange } = make('bybit', {
      fetchClosedPositions: [nativeClose],
      fetchOrderHistory: [
        { id: 'open', positionSide: 'both' },
        { id: 'close', positionSide: 'both' },
      ],
      fetchFills: fills,
      fetchIncome: [...income, funding],
    });
    const window = { account: 'acct', from: 1000, to: 5000 };
    const records = await exchange.fetchHistoricalPositions(window);
    expect(records).toMatchObject([{ closingOrderIds: ['close'], openedAt: undefined, fundingAttributed: false }]);
    expect(historyCompletenessOf(records)).toBeUndefined();
    (exchange as unknown as { utcNow: () => number }).utcNow = () => 5000;
    expect(await exchange.fetchHistoricalPositions(window)).toHaveProperty('incompleteReason', 'unresolvedLifecycle');
  });

  describe('TEAL-7 Y2 USDC position held through 8-hour settlements', () => {
    // Opened at 100, settled at 108 (+8, funding -0.5), closed at 110. The close books only +2, and
    // Bybit's closed-PnL row starts again at the settlement: entry 108, and none of the +8.
    const paid = (trade: ReturnType<typeof fill>, commission: number) => ({
      ...trade,
      commission,
      commissionAsset: 'USDT',
    });
    const opened = paid(fill('open', 1000, 'buy'), 0.4);
    const closed = paid(fill('close', 4000, 'sell'), 0.6);
    const restarted = (id: string, at: number, closedPnl: string) => ({
      ...close(id, at, 108),
      avgExitPrice: '110',
      closedPnl,
      openFee: '0',
      closeFee: '0.6',
    });
    const settlement = (at: number, profit: number, funding = 0, category = 'realized_pnl') => {
      const row = { symbol: 'BTCUSDT', asset: 'USDT', timestamp: at };
      return [
        { ...row, category, income: profit, tranId: `BTCUSDT-SETTLEMENT-${at}:flow` },
        ...(funding
          ? [{ ...row, category: 'funding', income: funding, tranId: `BTCUSDT-SETTLEMENT-${at}:funding` }]
          : []),
      ];
    };
    const read = (
      over: {
        rows?: Record<string, unknown>[];
        fills?: ReturnType<typeof fill>[];
        income?: Record<string, unknown>[];
        leg?: PositionSide | 'both';
      } = {},
    ) => {
      const fills = over.fills ?? [opened, closed];
      const { exchange } = make('bybit', {
        fetchClosedPositions: over.rows ?? [restarted('close', 4000, '1.4')],
        fetchOrderHistory: fills.map(({ orderId }) => ({ id: orderId, positionSide: over.leg ?? 'both' })),
        fetchFills: fills,
        fetchIncome: over.income ?? [
          ...positionEvidence([opened, closed], [1, 0], [0, 2]),
          ...settlement(2000, 8, -0.5),
        ],
      });
      return exchange.fetchHistoricalPositions({ account: 'acct', from: 1000, to: 9000 });
    };
    const whole = {
      openedAt: 1000,
      avgEntryPrice: 100,
      avgExitPrice: 110,
      realizedPnl: 10,
      fees: 1,
      funding: -0.5,
      fundingAttributed: true,
    };

    it.each([
      ['without the earlier funding', '1.4'],
      ['with the earlier funding', '0.9'],
    ])('adds the settled profit to a row that restarted, %s', async (_, closedPnl) => {
      const records = await read({ rows: [restarted('close', 4000, closedPnl)] });
      expect(records).toHaveLength(1);
      expect(records[0]).toMatchObject(whole);
      expect(records[0]).not.toHaveProperty('realizedPnlIncomplete');
    });

    it('does so when an engine from before the income mapper fix files the profit as funding', async () => {
      const income = [...positionEvidence([opened, closed], [1, 0], [0, 2]), ...settlement(2000, 8, -0.5, 'funding')];
      expect((await read({ income }))[0]).toMatchObject(whole);
    });

    it('adds every settlement once across a partial close', async () => {
      const partial = { ...paid(fill('part', 2500, 'sell'), 0.3), qty: 0.5 };
      const last = { ...closed, qty: 0.5 };
      const fills = [opened, partial, last];
      const records = await read({
        fills,
        rows: [
          { ...restarted('part', 2500, '0.7'), closedSize: '0.5', closeFee: '0.3' },
          { ...restarted('close', 4000, '-0.6'), closedSize: '0.5' },
        ],
        // +8 on the whole size, +1 closing half, then +1 on the half still open and nothing after it.
        income: [...positionEvidence(fills, [1, 0.5, 0], [0, 1, 0]), ...settlement(2000, 8), ...settlement(3000, 1)],
      });
      expect(records).toHaveLength(1);
      expect(records[0]).toMatchObject({ realizedPnl: 10, closeCount: 2, avgEntryPrice: 100 });
      expect(records[0]).not.toHaveProperty('realizedPnlIncomplete');
    });

    it('keeps a settlement out of the position opened after it', async () => {
      const again = [fill('open-2', 5000, 'buy', 'open-2', 108), fill('close-2', 6000, 'sell')];
      const fills = [opened, closed, ...again];
      const records = await read({
        fills,
        rows: [restarted('close', 4000, '1.4'), { ...restarted('close-2', 6000, '2'), closeFee: '0' }],
        income: [...positionEvidence(fills, [1, 0, 1, 0], [0, 2, 0, 2]), ...settlement(2000, 8, -0.5)],
      });
      expect(records).toHaveLength(2);
      expect(records[0]).toMatchObject(whole);
      expect(records[1]).toMatchObject({ openedAt: 5000, realizedPnl: 2, avgEntryPrice: 108, funding: 0 });
      expect(records[1]).not.toHaveProperty('realizedPnlIncomplete');
    });

    it('leaves the profit out and says so when two positions meet at the settlement', async () => {
      const flip = { ...fill('flip', 2000, 'sell', 'flip', 108), qty: 2 };
      const cover = fill('cover', 4000, 'buy', 'cover', 105);
      const fills = [fill('open', 1000, 'buy'), flip, cover];
      const records = await read({
        fills,
        rows: [
          { ...restarted('flip', 2000, '1'), avgExitPrice: '108', closeFee: '0' },
          { ...restarted('cover', 4000, '3'), side: 'Buy', avgExitPrice: '105', closeFee: '0' },
        ],
        income: [...positionEvidence(fills, [1, -1, 0], [0, 1, 3]), ...settlement(2000, 7)],
      });
      expect(
        records.map(({ side, realizedPnl, realizedPnlIncomplete }) => [side, realizedPnl, realizedPnlIncomplete]),
      ).toEqual([
        ['long', 1, true],
        ['short', 3, true],
      ]);
    });

    it('leaves the profit out of a hedge leg, whose share is unknown, and says so', async () => {
      expect(await read({ leg: PositionSide.Long })).toMatchObject([
        {
          openedAt: 1000,
          avgEntryPrice: 100,
          realizedPnl: 2,
          funding: 0,
          fundingAttributed: false,
          realizedPnlIncomplete: true,
        },
      ]);
    });

    it("marks a close shown alone after a settlement, at Bybit's own price", async () => {
      const records = await read({ rows: [restarted('close', 4000, '99')] });
      expect(records).toMatchObject([{ openedAt: undefined, avgEntryPrice: 108, realizedPnlIncomplete: true }]);
      const unopened = await read({
        fills: [closed],
        income: [...positionEvidence([closed], [0], [2]), ...settlement(2000, 8)],
      });
      expect(unopened).toMatchObject([{ openedAt: undefined, avgEntryPrice: 108, realizedPnlIncomplete: true }]);
    });

    it('does not mark a close shown alone when nothing was settled before it', async () => {
      const [record] = await read({
        fills: [closed],
        income: [...positionEvidence([closed], [0], [2]), ...settlement(4500, 8)],
      });
      expect(record).toMatchObject({ openedAt: undefined });
      expect(record).not.toHaveProperty('realizedPnlIncomplete');
    });
  });

  it('TEAL-7 Y2 reconciles funding over both closed-PnL rows of one order', async () => {
    const fills = [
      fill('open', 1000, 'buy'),
      { ...fill('tp-1', 2000, 'sell', 'tp'), qty: 0.5 },
      { ...fill('tp-2', 4000, 'sell', 'tp'), qty: 0.5 },
    ];
    const half = { qty: '1', closedSize: '0.5', openFee: '0.2', closeFee: '0.3' };
    const { exchange } = make('bybit', {
      fetchClosedPositions: [
        { ...close('tp', 4000), ...half, closedPnl: '9.5' },
        { ...close('tp', 2000), ...half, closedPnl: '4.5' },
      ],
      fetchOrderHistory: ['open', 'tp'].map((id) => ({ id, positionSide: 'both' })),
      fetchFills: fills,
      fetchIncome: [
        ...positionEvidence(fills, [1, 0.5, 0], [0, 5, 5]),
        {
          symbol: 'BTCUSDT',
          asset: 'USDT',
          category: 'funding',
          incomeType: 'FUNDING_FEE',
          income: 5,
          timestamp: 3000,
          tranId: 'funding',
        },
      ],
    });
    const records = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1000, to: 5000 });
    expect(records).toMatchObject([
      { closedSize: 1, realizedPnl: 10, fees: 1, funding: 5, closeCount: 2, closingOrderIds: ['tp'], openedAt: 1000 },
    ]);
  });

  describe('TEAL-7 Y2 hedge legs held through symbol funding', () => {
    const openLong = fill('open-long', 1000, 'buy');
    const openShort = fill('open-short', 1500, 'sell', 'open-short', 120);
    const closeLong = fill('close-long', 4000, 'sell');
    const closeShort = fill('close-short', 4500, 'buy', 'close-short', 115);
    const longIncome = positionEvidence([openLong, closeLong], [1, 0], [0, 10]);
    const shortIncome = positionEvidence([openShort, closeShort], [-1, 0], [0, 5]);
    const read = async (fundingAt: number, longNet: string, income: Record<string, unknown>[] = longIncome) => {
      const { exchange } = make('bybit', {
        fetchClosedPositions: [
          { ...close('close-long', 4000), closedPnl: longNet, openFee: '0.4', closeFee: '0.6' },
          {
            ...close('close-short', 4500, 120),
            side: 'Buy',
            avgExitPrice: '115',
            closedPnl: '3.5',
            openFee: '0.4',
            closeFee: '0.6',
          },
        ],
        fetchOrderHistory: [
          { id: 'open-long', positionSide: PositionSide.Long },
          { id: 'close-long', positionSide: PositionSide.Long },
          { id: 'open-short', positionSide: PositionSide.Short },
          { id: 'close-short', positionSide: PositionSide.Short },
        ],
        fetchFills: [openLong, openShort, closeLong, closeShort],
        fetchIncome: [
          ...income,
          ...shortIncome,
          {
            symbol: 'BTCUSDT',
            asset: 'USDT',
            category: 'funding',
            incomeType: 'FUNDING_FEE',
            income: -2.5,
            timestamp: fundingAt,
            tranId: 'hedge-funding',
          },
        ],
      });
      return exchange.fetchHistoricalPositions({ account: 'acct', from: 1000, to: 5000 });
    };

    it('publishes both legs with funding left out of profit and marked unattributed', async () => {
      const records = await read(2000, '7');
      expect(records).toHaveLength(2);
      expect(records[0]).toMatchObject({ positionSide: 'long', realizedPnl: 10, fees: 1 });
      expect(records[1]).toMatchObject({ positionSide: 'short', realizedPnl: 5, fees: 1 });
      for (const record of records) expect(record).toMatchObject({ funding: 0, fundingAttributed: false });
      expect(historyCompletenessOf(records)).toBeUndefined();
    });

    it('marks only the leg that was open when funding was charged', async () => {
      const records = await read(4200, '9');
      expect(records.map((record) => record.fundingAttributed)).toEqual([true, false]);
    });

    it('still reconciles a leg that no funding touched', async () => {
      const records = await read(4200, '7');
      expect(records.map((record) => record.openedAt)).toEqual([undefined, 1500]);
      expect(historyCompletenessOf(records)).toBeUndefined();
    });

    it('shows only the close of a funded leg without native cash flow', async () => {
      const [opened, closed] = longIncome;
      const records = await read(2000, '7', [opened, { ...closed, tradeCashFlow: '' }]);
      expect(records.map((record) => record.openedAt)).toEqual([undefined, 1500]);
      expect(historyCompletenessOf(records)).toBeUndefined();
    });
  });

  it('TEAL-7 Y1 keeps two real reopenings at the same entry price separate', async () => {
    const rows = [close('c1', 1200), close('c2', 1400)];
    const fills = [
      fill('1', 1100, 'buy'),
      fill('2', 1200, 'sell', 'c1'),
      fill('3', 1300, 'buy'),
      fill('4', 1400, 'sell', 'c2'),
    ];
    const orders = fills.map((item) => ({ id: item.orderId, positionSide: 'both' }));
    const { exchange } = make('bybit', {
      fetchClosedPositions: rows,
      fetchOrderHistory: orders,
      fetchFills: fills,
      fetchIncome: positionEvidence(fills, [1, 0, 1, 0], [0, 10, 0, 10]),
    });
    const records = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1000, to: 1500 });
    expect(records).toHaveLength(2);
    expect(records.map((record) => record.closedSize)).toEqual([1, 1]);
    expect(records.map((record) => record.closeCount)).toEqual([1, 1]);
  });

  it('TEAL-7 Y1 keeps one lifecycle together after an add changes its entry price', async () => {
    const rows = [close('c1', 2000), close('c2', 4000, 110)];
    const fills = [
      { ...fill('1', 1000, 'buy'), qty: 2 },
      fill('2', 2000, 'sell', 'c1'),
      fill('3', 3000, 'buy', 'add', 120),
      { ...fill('4', 4000, 'sell', 'c2', 115), qty: 2 },
    ];
    rows[1].closedSize = '2';
    rows[1].avgExitPrice = '115';
    const orders = fills.map((item) => ({ id: item.orderId, positionSide: 'both' }));
    const { exchange } = make('bybit', {
      fetchClosedPositions: rows,
      fetchOrderHistory: orders,
      fetchFills: fills,
      fetchIncome: positionEvidence(fills, [2, 1, 2, 0], [0, 10, 0, 10]),
    });
    const records = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1000, to: 5000 });
    expect(records).toHaveLength(1);
    expect(records[0]).toMatchObject({ closedSize: 3, closeCount: 2, realizedPnl: 20 });
    expect(records[0].avgEntryPrice).toBeCloseTo(320 / 3, 10);
    expect(records[0].avgExitPrice).toBeCloseTo(340 / 3, 10);
  });

  it('TEAL-7 Y1 overlapping history upserts cannot turn two +10 closes into +30', async () => {
    const rows = [close('c1', 2000), close('c2', 4000)];
    const fills = [
      fill('1', 1000, 'buy'),
      fill('2', 2000, 'sell', 'c1'),
      fill('3', 3000, 'buy'),
      fill('4', 4000, 'sell', 'c2'),
    ];
    const orders = fills.map((item) => ({ id: item.orderId, positionSide: 'both' }));
    const first = make('bybit', {
      fetchClosedPositions: rows.slice(0, 1),
      fetchOrderHistory: orders.slice(0, 2),
      fetchFills: fills.slice(0, 2),
      fetchIncome: positionEvidence(fills.slice(0, 2), [1, 0], [0, 10]),
    }).exchange;
    const second = make('bybit', {
      fetchClosedPositions: rows,
      fetchOrderHistory: orders,
      fetchFills: fills,
      fetchIncome: positionEvidence(fills, [1, 0, 1, 0], [0, 10, 0, 10]),
    }).exchange;
    const stored = new Map<string, number>();
    for (const { exchange, to } of [
      { exchange: first, to: 2500 },
      { exchange: second, to: 5000 },
    ]) {
      for (const record of await exchange.fetchHistoricalPositions({ account: 'acct', from: 1000, to })) {
        stored.set(record.key, record.realizedPnl);
      }
    }
    expect([...stored.values()].reduce((sum, value) => sum + value, 0)).toBe(20);
    expect(stored.size).toBe(2);
  });

  describe('TEAL-7 Y1 the lifecycle order axis', () => {
    const fills = [fill('1', 1100, 'buy', 'open'), fill('2', 1200, 'sell', 'c1')];
    const legs = [
      { id: 'open', positionSide: 'both' },
      { id: 'c1', positionSide: 'both' },
    ];
    const retained = <T>(rows: T[]) =>
      withHistoryCompleteness([...rows], { incomplete: true, reason: 'retentionLimit' });
    const canonical = (orders: (command: Record<string, unknown>) => unknown) => {
      const made = make('bybit', {
        fetchClosedPositions: [close('c1', 1200)],
        fetchFills: fills,
        fetchIncome: positionEvidence(fills, [1, 0], [0, 10]),
      });
      const answer = made.command.getMockImplementation()!;
      made.command.mockImplementation(async (c, options) =>
        c.op === 'fetchOrderHistory' ? orders(c) : answer(c, options),
      );
      return made;
    };
    const window = { account: 'acct', from: 1000, to: 1500 };

    it('publishes joined lifecycles although expired unfilled orders are unavailable', async () => {
      const { exchange, command } = canonical(() => retained(legs));
      const records = await exchange.fetchHistoricalPositions(window);
      expect(records).toHaveLength(1);
      expect(historyCompletenessOf(records)).toBeUndefined();
      // A row cap on the 14-day lookback would leave a busy account incomplete for good.
      const read = command.mock.calls.find(([c]) => c.op === 'fetchFills')![0];
      expect(read.limit).toBeUndefined();
    });

    it('waits for an order read a retry can finish, not for one that is always capped', async () => {
      const gap = (reason: string) => () => withHistoryCompleteness([...legs], { incomplete: true, reason });
      const passing = await canonical(gap('laterPageFailed')).exchange.fetchHistoricalPositions(window);
      expect(passing).toEqual([]);
      expect(passing).toHaveProperty('incompleteReason', 'laterPageFailed');
      const capped = await canonical(gap('pageBudget')).exchange.fetchHistoricalPositions(window);
      expect(capped).toHaveLength(1);
      expect(historyCompletenessOf(capped)).toBeUndefined();
    });

    it.each(['open', 'c1'])('searches outside the window for the missed order %s', async (missed) => {
      const { exchange } = canonical((c) =>
        retained(c.symbol ? legs.filter((order) => order.id === missed) : legs.filter((order) => order.id !== missed)),
      );
      const records = await exchange.fetchHistoricalPositions(window);
      expect(records).toMatchObject([{ closingOrderIds: ['c1'], openedAt: 1100 }]);
      expect(historyCompletenessOf(records)).toBeUndefined();
    });

    it.each(['open', 'c1'])('shows the close alone when order %s is never found', async (missed) => {
      const { exchange } = canonical((c) => retained(c.symbol ? [] : legs.filter((order) => order.id !== missed)));
      const records = await exchange.fetchHistoricalPositions(window);
      expect(records).toMatchObject([
        { closingOrderIds: ['c1'], positionSide: 'both', side: 'long', openedAt: undefined },
      ]);
      expect(historyCompletenessOf(records)).toBeUndefined();
    });

    it('waits for a leg whose search failed', async () => {
      const { exchange } = canonical((c) => {
        if (c.symbol) throw new ExchangeError('reset', { message: 'reset', kind: 'network' });
        return retained([]);
      });
      const records = await exchange.fetchHistoricalPositions(window);
      expect(records).toEqual([]);
      expect(records).toHaveProperty('incompleteReason', 'unresolvedLifecycle');
    });
  });

  describe('TEAL-1127 history before the window', () => {
    const HOUR = 60 * 60_000;
    const DAY = 24 * HOUR;
    const now = 1_795_997_100_000;
    const from = now - 3 * DAY;
    const to = from + HOUR;
    type Trade = { id: string; at: number; side: 'buy' | 'sell'; qty: number; order?: string; price?: number };
    /** Answers every axis from one list of trades, inside the range each read asks for. */
    const bybit = (trades: Trade[], fail?: (command: Record<string, unknown>) => unknown) => {
      const { exchange, command } = make('bybit', {});
      (exchange as unknown as { utcNow: () => number }).utcNow = () => now;
      let size = 0;
      const all = trades.map((trade) => {
        size += trade.side === 'buy' ? trade.qty : -trade.qty;
        return { ...trade, order: trade.order ?? trade.id, price: trade.price ?? 100, after: size };
      });
      const reads: Array<Record<string, unknown>> = [];
      command.mockImplementation(async (c) => {
        reads.push(c);
        const failure = fail?.(c);
        if (failure !== undefined) return failure;
        const seen = all.filter(({ at }) => at >= Number(c.from) && at <= Number(c.to));
        switch (c.op) {
          case 'fetchClosedPositions':
            return seen
              .filter(({ side }) => side === 'sell')
              .map(({ order, at, qty }) => ({
                ...close(order, at),
                closedSize: String(qty),
                closedPnl: String(10 * qty),
                openFee: '0',
                closeFee: '0',
              }));
          case 'fetchOrderHistory':
            return all
              .filter(
                (trade, index) => all.findIndex(({ order }) => order === trade.order) === index && seen.includes(trade),
              )
              .map(({ order, at }) => ({ id: order, symbol: 'BTCUSDT', positionSide: 'both', createdTime: at }));
          case 'fetchFills':
            return seen.map((t) => ({ ...fill(t.id, t.at, t.side, t.order, t.price), qty: t.qty }));
          case 'fetchIncome':
            return seen.map((t) => ({
              tradeId: t.id,
              symbol: 'BTCUSDT',
              positionAfter: String(t.after),
              executionQuantity: String(t.qty),
              tradeCashFlow: String(t.side === 'sell' ? 10 * t.qty : 0),
              asset: 'USDT',
              timestamp: t.at,
              income: 0,
              category: 'other',
            }));
          default:
            return [];
        }
      });
      return { exchange, reads, window: { account: 'acct', from, to } };
    };
    const buy = (id: string, at: number, qty = 1): Trade => ({ id, at, side: 'buy', qty });
    const sell = (id: string, at: number, qty = 1): Trade => ({ id, at, side: 'sell', qty, price: 110 });

    it('reads the window alone when nothing was open at its start', async () => {
      const { exchange, reads, window } = bybit([buy('o', from + 1000), sell('c', from + 2000)]);
      expect(await exchange.fetchHistoricalPositions(window)).toMatchObject([{ openedAt: from + 1000 }]);
      expect(reads.map(({ op, symbol, from: start, to: end }) => [op, symbol, start, end])).toEqual([
        ['fetchClosedPositions', undefined, from, to],
        ['fetchOrderHistory', undefined, from, to],
        ['fetchFills', undefined, from, to],
        ['fetchIncome', undefined, from, to],
      ]);
    });

    it('does not look back for a position that was open and stays open', async () => {
      const { exchange, reads, window } = bybit([buy('o', from - 40 * DAY, 3), sell('c', from + 2000)]);
      const records = await exchange.fetchHistoricalPositions(window);
      expect(records).toMatchObject([{ closingOrderIds: ['c'], closedSize: 1, openedAt: undefined }]);
      expect(historyCompletenessOf(records)).toBeUndefined();
      expect(reads).toHaveLength(4);
    });

    it('finds the opening of a position held 40 days, and stops once it is flat', async () => {
      const { exchange, reads, window } = bybit([
        buy('old', from - 300 * DAY),
        sell('old-close', from - 299 * DAY),
        buy('o', from - 40 * DAY, 2),
        sell('part', from - 20 * DAY),
        sell('c', from + 2000),
      ]);
      const records = await exchange.fetchHistoricalPositions(window);
      expect(records).toMatchObject([
        { openedAt: from - 40 * DAY, closedSize: 2, closeCount: 2, closingOrderIds: ['c', 'part'] },
      ]);
      expect(historyCompletenessOf(records)).toBeUndefined();
      const earliest = Math.min(...reads.map((read) => Number(read.from)));
      expect(earliest).toBeLessThanOrEqual(from - 40 * DAY);
      expect(earliest).toBeGreaterThan(from - 48 * DAY);
      expect(reads.slice(4).every(({ symbol }) => symbol === 'BTCUSDT')).toBe(true);

      // A later window in the same session re-reads only itself and the span that is still open-ended.
      reads.length = 0;
      await exchange.fetchHistoricalPositions({ ...window, to: to + 1 });
      expect(reads).toHaveLength(8);
    });

    it('stops at two years and shows the close alone', async () => {
      const { exchange, reads, window } = bybit([buy('o', now - 800 * DAY), sell('c', from + 2000)]);
      const records = await exchange.fetchHistoricalPositions(window);
      expect(records).toMatchObject([{ closingOrderIds: ['c'], openedAt: undefined, closedSize: 1 }]);
      expect(historyCompletenessOf(records)).toBeUndefined();
      expect(Math.min(...reads.map((read) => Number(read.from)))).toBe(now - 729 * DAY);
    });

    it('shows the close alone when Bybit refuses older history, and retries a passing failure', async () => {
      const trades = [buy('o', from - 40 * DAY), sell('c', from + 2000)];
      const refusing = (kind: 'rejected' | 'network') => (c: Record<string, unknown>) => {
        if (c.op === 'fetchFills' && c.symbol) throw new ExchangeError('no', { message: 'no', kind });
        return undefined;
      };
      const refused = bybit(trades, refusing('rejected'));
      const records = await refused.exchange.fetchHistoricalPositions(refused.window);
      expect(records).toMatchObject([{ closingOrderIds: ['c'], openedAt: undefined }]);
      expect(historyCompletenessOf(records)).toBeUndefined();
      const passing = bybit(trades, refusing('network'));
      await expect(passing.exchange.fetchHistoricalPositions(passing.window)).rejects.toThrow('no');
    });

    it('reports rows that exceed their order once, without naming the order', async () => {
      const row = { ...close('tp-private', from + 1000), qty: '1' };
      const { exchange, window } = bybit([], (c) =>
        c.op === 'fetchClosedPositions'
          ? [row, { ...row, createdTime: String(from + 2000), updatedTime: String(from + 2000) }]
          : undefined,
      );
      const log = vi.spyOn(exchange as unknown as { log: (...args: unknown[]) => void }, 'log');
      const records = await exchange.fetchHistoricalPositions(window);
      expect(records).toMatchObject([{ closedAt: from + 2000, closedSize: 1 }]);
      expect(await exchange.fetchHistoricalPositions(window)).toEqual(records);
      const reports = log.mock.calls.filter(([message]) => String(message).includes('exceed its size'));
      expect(reports).toHaveLength(1);
      expect(JSON.stringify(reports)).not.toMatch(/tp-private|acct|BTCUSDT/);
    });

    it('finds the earlier position a resting order also closed', async () => {
      const { exchange, window } = bybit(
        [
          buy('a', from - 2 * HOUR),
          { ...sell('r1', from - HOUR), order: 'resting' },
          buy('b', from + 1000),
          { ...sell('r2', from + 2000), order: 'resting' },
        ],
        (c) => (c.op === 'fetchClosedPositions' ? [{ ...close('resting', from + 2000), closedSize: '2' }] : undefined),
      );
      const records = await exchange.fetchHistoricalPositions(window);
      expect(records).toMatchObject([
        {
          closedSize: 1,
          closedAt: from - HOUR,
          closingOrderIds: ['resting'],
          realizedPnl: 10,
          fundingAttributed: true,
        },
        {
          closedSize: 1,
          closedAt: from + 2000,
          closingOrderIds: ['resting'],
          realizedPnl: 10,
          fundingAttributed: true,
        },
      ]);
    });
  });

  it('bybit folds the reported rows with hedge legs joined from the order axis', async () => {
    const rows = [
      {
        symbol: 'BTCUSDT',
        orderId: 'o1',
        side: 'Sell',
        closedSize: '1',
        avgEntryPrice: '100',
        avgExitPrice: '110',
        closedPnl: '10',
        openFee: '0',
        closeFee: '0',
        createdTime: '1000',
        updatedTime: '1001',
      },
      {
        symbol: 'BTCUSDT',
        orderId: 'o2',
        side: 'Buy',
        closedSize: '1',
        avgEntryPrice: '120',
        avgExitPrice: '115',
        closedPnl: '5',
        openFee: '0',
        closeFee: '0',
        createdTime: '2000',
        updatedTime: '2001',
      },
    ];
    const fills = [
      fill('f1', 900, 'buy', 'open-long'),
      fill('f2', 1001, 'sell', 'o1', 110),
      fill('f3', 1900, 'sell', 'open-short', 120),
      fill('f4', 2001, 'buy', 'o2', 115),
    ];
    const orders = [
      { id: 'open-long', positionSide: PositionSide.Long },
      { id: 'open-short', positionSide: PositionSide.Short },
      { id: 'o1', positionSide: PositionSide.Long },
      { id: 'o2', positionSide: PositionSide.Short },
    ];
    const { exchange, command } = make('bybit', {
      fetchClosedPositions: rows,
      fetchOrderHistory: orders,
      fetchFills: fills,
      fetchIncome: positionEvidence(fills, [1, 0, -1, 0], [0, 10, 0, 5]),
    });
    const records = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1, to: 3000 });
    expect(command).toHaveBeenCalledWith(
      { op: 'fetchClosedPositions', symbol: undefined, from: 1, to: 3000 },
      { report: false },
    );
    expect(records.map((record) => record.positionSide)).toEqual([PositionSide.Long, PositionSide.Short]);
    expect(records.map((record) => record.realizedPnl)).toEqual([10, 5]);
    expect(records).toHaveLength(2);
  });

  it.each([{ orders: [] }, { orders: [{ id: 'known', positionSide: PositionSide.Long }] }])(
    'keeps a closed-PnL range unresolved when the order axis omits a closing order: %j',
    async ({ orders }) => {
      const rows = [
        {
          symbol: 'BTCUSDT',
          orderId: 'known',
          side: 'Sell',
          closedSize: '1',
          avgEntryPrice: '100',
          avgExitPrice: '110',
          closedPnl: '10',
          updatedTime: '1001',
        },
        {
          symbol: 'BTCUSDT',
          orderId: 'missing',
          side: 'Sell',
          closedSize: '1',
          avgEntryPrice: '100',
          avgExitPrice: '120',
          closedPnl: '20',
          updatedTime: '1002',
        },
      ];
      const original = structuredClone(rows);
      const responses = { fetchClosedPositions: rows, fetchOrderHistory: orders };
      // Canonical bybit now joins native lifecycles (unresolvedLifecycle); this pins the
      // closed-PnL aggregate that the bybitdemo variant keeps (moved off 'bybit' in the #3679 master merge).
      const { exchange } = make('bybitdemo', responses);
      const unresolved = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1, to: 2000 });
      // A partial aggregate could later acquire a different first-order key.
      // Retain the source rows and publish no confident aggregate until every join resolves.
      expect(unresolved).toEqual([]);
      expect(unresolved).toHaveProperty('incomplete', true);
      expect(unresolved).toHaveProperty('incompleteReason', 'unresolvedHedgeLeg');
      expect(rows).toEqual(original);
      responses.fetchOrderHistory = [
        { id: 'known', positionSide: PositionSide.Long },
        { id: 'missing', positionSide: PositionSide.Long },
      ];
      const repaired = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1, to: 2000 });
      expect(repaired).toHaveLength(1);
      expect(repaired[0]).toMatchObject({ positionSide: PositionSide.Long, closeCount: 2, closedSize: 2 });
      expect(repaired).not.toHaveProperty('incomplete');
    },
  );

  describe('a closing order the window read missed (TEALSTREET-NEXT-EK8)', () => {
    // The closed-PnL aggregate, which the variants keep; canonical bybit's search is pinned below.
    const HOUR = 60 * 60_000;
    const DAY = 24 * HOUR;
    // A 5-minute ingestion window, as `HistoricalIngestionWorker` quantizes it.
    const from = 1_795_997_100_000;
    const to = from + 5 * 60_000;
    // `/v5/position/closed-pnl` for a stop that fired inside the window: no leg on the row.
    const stopClose = {
      symbol: 'DOGEUSDT',
      orderId: 'f3b1c2d4-tp',
      side: 'Sell',
      qty: '1000',
      orderType: 'Market',
      execType: 'Trade',
      closedSize: '1000',
      avgEntryPrice: '0.16012',
      avgExitPrice: '0.16420',
      cumExitValue: '164.2',
      closedPnl: '3.9',
      openFee: '0.0880',
      closeFee: '0.0903',
      leverage: '10',
      createdTime: String(from + 61_000),
      updatedTime: String(from + 61_000),
    };
    // An unrelated order the window read did return, so the read itself succeeded.
    const unrelated = { id: 'other', symbol: 'BTCUSDT', positionSide: PositionSide.Long, createdTime: from + 1_000 };

    type Read = { symbol?: string; from: number; to: number };
    /**
     * Answers each order-history read from the orders created inside its range, as V5 does.
     * `answer` may replace a symbol-scoped search read's reply, or throw in its place.
     */
    const venue = (
      orders: Array<{ id: string; symbol: string; positionSide: string; createdTime: number }>,
      answer?: (read: Read, rows: unknown[]) => unknown,
    ) => {
      const exchange = new RustEngineExchange('bybitdemo', { key: 'k', secret: 's' }, new FrameStore());
      exchanges.push(exchange);
      adoptEngineCapabilities(exchange);
      (exchange as unknown as { utcNow: () => number }).utcNow = () => to + 30 * DAY;
      const reads: Read[] = [];
      const reported: Array<boolean | undefined> = [];
      vi.spyOn(exchange as unknown as { command: Command }, 'command').mockImplementation(async (c, options) => {
        if (c.op === 'fetchClosedPositions') return [stopClose];
        const read = { symbol: c.symbol as string | undefined, from: Number(c.from), to: Number(c.to) };
        reads.push(read);
        reported.push(options?.report);
        const rows = orders.filter(
          (o) => (!read.symbol || o.symbol === read.symbol) && o.createdTime >= read.from && o.createdTime <= read.to,
        );
        return read.symbol && answer ? answer(read, rows) : rows;
      });
      return { exchange, reads, reported };
    };
    const ancient = {
      id: 'f3b1c2d4-tp',
      symbol: 'DOGEUSDT',
      positionSide: PositionSide.Long,
      createdTime: from - 8 * DAY,
    };
    const window = (start: number) => ({ account: 'acct', from: start, to: start + 5 * 60_000 });

    it('joins a stop placed hours before the window to its hedge leg', async () => {
      const stop = {
        id: 'f3b1c2d4-tp',
        symbol: 'DOGEUSDT',
        positionSide: PositionSide.Long,
        createdTime: from - 3 * HOUR,
      };
      const { exchange, reads } = venue([unrelated, stop]);
      const records = await exchange.fetchHistoricalPositions({ account: 'acct', from, to });
      expect(records).not.toHaveProperty('incomplete');
      expect(records).toHaveLength(1);
      expect(records[0]).toMatchObject({ symbol: 'DOGEUSDT', positionSide: PositionSide.Long, closedSize: 1000 });
      // The window read, then one symbol-scoped span per side per step until it joined.
      expect(reads).toEqual([
        { symbol: undefined, from, to },
        { symbol: 'DOGEUSDT', from: from - HOUR, to: from },
        { symbol: 'DOGEUSDT', from: to, to: to + HOUR },
        { symbol: 'DOGEUSDT', from: from - DAY, to: from - HOUR },
        { symbol: 'DOGEUSDT', from: to + HOUR, to: to + DAY },
      ]);
    });

    it('joins a one-way close whose order the venue dates after the window', async () => {
      const late = { id: 'f3b1c2d4-tp', symbol: 'DOGEUSDT', positionSide: 'both', createdTime: to + 20 * 60_000 };
      const { exchange } = venue([unrelated, late]);
      const records = await exchange.fetchHistoricalPositions({ account: 'acct', from, to });
      expect(records).not.toHaveProperty('incomplete');
      expect(records[0]).toMatchObject({ positionSide: 'both' });
    });

    it('searches nothing when the window read joined every close', async () => {
      const inside = {
        id: 'f3b1c2d4-tp',
        symbol: 'DOGEUSDT',
        positionSide: PositionSide.Short,
        createdTime: from + 60_000,
      };
      const { exchange, reads } = venue([inside]);
      await exchange.fetchHistoricalPositions({ account: 'acct', from, to });
      expect(reads).toEqual([{ symbol: undefined, from, to }]);
    });

    it('joins the close to its own order, never to a same-symbol decoy found earlier', async () => {
      // Found first, in the 1h span: a different order on the same symbol, on the other leg.
      const decoy = {
        id: 'a9e0-decoy',
        symbol: 'DOGEUSDT',
        positionSide: PositionSide.Short,
        createdTime: from - 30 * 60_000,
      };
      const stop = {
        id: 'f3b1c2d4-tp',
        symbol: 'DOGEUSDT',
        positionSide: PositionSide.Long,
        createdTime: from - 3 * HOUR,
      };
      const { exchange, reads } = venue([unrelated, decoy, stop]);
      const records = await exchange.fetchHistoricalPositions({ account: 'acct', from, to });
      expect(records).not.toHaveProperty('incomplete');
      expect(records).toHaveLength(1);
      expect(records[0]).toMatchObject({ symbol: 'DOGEUSDT', positionSide: PositionSide.Long });
      // The decoy joined nothing, so the search went on to the 1d span that holds the stop.
      expect(reads).toHaveLength(5);
    });

    it('stays unresolvedHedgeLeg past seven days, and never searches the future', async () => {
      const { exchange, reads } = venue([unrelated, ancient]);
      (exchange as unknown as { utcNow: () => number }).utcNow = () => to + 2 * HOUR;
      const records = await exchange.fetchHistoricalPositions({ account: 'acct', from, to });
      expect(records).toEqual([]);
      expect(records).toHaveProperty('incompleteReason', 'unresolvedHedgeLeg');
      expect(reads.slice(1)).toEqual([
        { symbol: 'DOGEUSDT', from: from - HOUR, to: from },
        { symbol: 'DOGEUSDT', from: to, to: to + HOUR },
        { symbol: 'DOGEUSDT', from: from - DAY, to: from - HOUR },
        { symbol: 'DOGEUSDT', from: to + HOUR, to: to + 2 * HOUR },
        { symbol: 'DOGEUSDT', from: from - 7 * DAY, to: from - DAY },
      ]);
    });

    it('a failed search leaves the close unresolved for the window retry', async () => {
      const exchange = new RustEngineExchange('bybitdemo', { key: 'k', secret: 's' }, new FrameStore());
      exchanges.push(exchange);
      adoptEngineCapabilities(exchange);
      let reads = 0;
      vi.spyOn(exchange as unknown as { command: Command }, 'command').mockImplementation(async (c) => {
        if (c.op === 'fetchClosedPositions') return [stopClose];
        if (reads++ === 0) return [unrelated];
        throw new Error('bybit order history 10006');
      });
      const records = await exchange.fetchHistoricalPositions({ account: 'acct', from, to });
      expect(records).toHaveProperty('incompleteReason', 'unresolvedHedgeLeg');
    });

    it('does not repeat a search that came up empty when the same window is retried', async () => {
      const { exchange, reads } = venue([unrelated, ancient]);
      await exchange.fetchHistoricalPositions(window(from));
      expect(reads).toHaveLength(7);
      reads.length = 0;
      const retried = await exchange.fetchHistoricalPositions(window(from));
      expect(retried).toHaveProperty('incompleteReason', 'unresolvedHedgeLeg');
      expect(reads).toEqual([{ symbol: undefined, from, to }]);
    });

    it('searches the window again once its empty search is a day old', async () => {
      const { exchange, reads } = venue([unrelated, ancient]);
      const clock = exchange as unknown as { utcNow: () => number };
      const searchedAt = clock.utcNow();
      await exchange.fetchHistoricalPositions(window(from));
      reads.length = 0;
      // An order still resting when searched is absent from history until it ends.
      clock.utcNow = () => searchedAt + DAY - 1;
      await exchange.fetchHistoricalPositions(window(from));
      expect(reads).toHaveLength(1);
      clock.utcNow = () => searchedAt + DAY;
      await exchange.fetchHistoricalPositions(window(from));
      expect(reads).toHaveLength(8);
    });

    it('still searches for the same order in a new window', async () => {
      const { exchange, reads } = venue([unrelated, ancient]);
      await exchange.fetchHistoricalPositions(window(from));
      reads.length = 0;
      await exchange.fetchHistoricalPositions(window(from - 5 * 60_000));
      expect(reads).toHaveLength(7);
      expect(reads.slice(1).every((read) => read.symbol === 'DOGEUSDT')).toBe(true);
    });

    it('searches again on retry when a search read failed', async () => {
      let fail = true;
      const { exchange, reads } = venue([unrelated, ancient], (read, rows) => {
        if (fail && read.from === from - DAY) throw new Error('bybit order history 10006');
        return rows;
      });
      await exchange.fetchHistoricalPositions(window(from));
      fail = false;
      reads.length = 0;
      await exchange.fetchHistoricalPositions(window(from));
      expect(reads).toHaveLength(7);
    });

    it('searches again on retry when a search read came back incomplete', async () => {
      let partial = true;
      const { exchange, reads } = venue([unrelated, ancient], (read, rows) =>
        partial && read.from === from - 7 * DAY
          ? withHistoryCompleteness(rows, { incomplete: true, reason: 'pageBudget' })
          : rows,
      );
      await exchange.fetchHistoricalPositions(window(from));
      partial = false;
      reads.length = 0;
      await exchange.fetchHistoricalPositions(window(from));
      expect(reads).toHaveLength(7);
    });

    it('remembers an empty search whose reads only miss expired unfilled orders', async () => {
      const { exchange, reads } = venue([unrelated, ancient], (_read, rows) =>
        withHistoryCompleteness(rows, { incomplete: true, reason: 'retentionLimit' }),
      );
      await exchange.fetchHistoricalPositions(window(from));
      reads.length = 0;
      await exchange.fetchHistoricalPositions(window(from));
      expect(reads).toHaveLength(1);
    });

    it('remembers a bounded number of empty searches, oldest forgotten first', async () => {
      const { exchange, reads } = venue([unrelated, ancient]);
      const remembered = 256;
      for (let i = 0; i <= remembered; i++) await exchange.fetchHistoricalPositions(window(from - i * 5 * 60_000));
      reads.length = 0;
      // The newest window is still remembered; the first one has been evicted.
      await exchange.fetchHistoricalPositions(window(from - remembered * 5 * 60_000));
      expect(reads).toHaveLength(1);
      await exchange.fetchHistoricalPositions(window(from));
      expect(reads).toHaveLength(8);
    });

    describe('through the real command() report gate (no engine, so every real read fails)', () => {
      const engineless = (route: (c: Record<string, unknown>) => 'real' | unknown[]) => {
        const exchange = new RustEngineExchange('bybitdemo', { key: 'k', secret: 's' }, new FrameStore());
        exchanges.push(exchange);
        adoptEngineCapabilities(exchange);
        type Internals = { command: Command; reportCommandError: (error: unknown, op?: string) => void };
        const internals = exchange as unknown as Internals;
        const real = internals.command;
        const reportCommandError = vi.spyOn(internals, 'reportCommandError').mockImplementation(() => undefined);
        vi.spyOn(internals, 'command').mockImplementation(async (c, options) => {
          const answer = c.op === 'fetchClosedPositions' ? [stopClose] : route(c);
          return answer === 'real' ? real(c, options) : answer;
        });
        return { exchange, reportCommandError };
      };

      it('still reports a failed window order read', async () => {
        const { exchange, reportCommandError } = engineless(() => 'real');
        await expect(exchange.fetchHistoricalPositions(window(from))).rejects.toThrow('could not read the order axis');
        expect(reportCommandError).toHaveBeenCalledTimes(1);
        expect(reportCommandError).toHaveBeenCalledWith(expect.any(Error), 'fetchOrderHistory');
      });

      it('reports none of the failed search reads', async () => {
        const { exchange, reportCommandError } = engineless((c) => (c.symbol ? 'real' : [unrelated]));
        const records = await exchange.fetchHistoricalPositions(window(from));
        expect(records).toHaveProperty('incompleteReason', 'unresolvedHedgeLeg');
        expect(reportCommandError).not.toHaveBeenCalled();
      });

      it('still reports a direct order-history read', async () => {
        const { exchange, reportCommandError } = engineless(() => 'real');
        await expect(exchange.fetchHistoricalOrders({ symbol: 'DOGEUSDT', from, to })).rejects.toThrow();
        expect(reportCommandError).toHaveBeenCalledWith(expect.any(Error), 'fetchOrderHistory');
      });
    });

    it('does not report a failed search read; it logs it at info level', async () => {
      const { exchange, reported } = venue([unrelated, ancient], () => {
        throw new ExchangeError('bybit order history 10006', {
          message: 'rate limited',
          kind: 'rateLimited',
          outcome: 'notSent',
        });
      });
      const logs: Array<[string, LogSeverity, unknown]> = [];
      exchange.on('log', (message: string, severity: LogSeverity, event: unknown) =>
        logs.push([message, severity, event]),
      );
      const records = await exchange.fetchHistoricalPositions(window(from));
      expect(records).toHaveProperty('incompleteReason', 'unresolvedHedgeLeg');
      // The window read keeps command()'s default reporting; every search read opts out.
      expect(reported[0]).toBeUndefined();
      expect(reported.slice(1)).toEqual([false, false, false, false, false, false]);
      const searchLogs = logs.filter(
        ([, , event]) => (event as { code?: string })?.code === 'bybit.hedge_leg.search_failed',
      );
      expect(searchLogs).toHaveLength(1);
      const [message, severity, event] = searchLogs[0];
      expect(severity).toBe(LogSeverity.Info);
      expect(message).toContain('rateLimited');
      expect(event).toEqual({
        level: 'info',
        code: 'bybit.hedge_leg.search_failed',
        message: expect.stringContaining('unresolvedHedgeLeg'),
        fields: { kind: 'rateLimited', failureCount: 6 },
      });
    });
  });

  it('retains a positively joined one-way leg', async () => {
    const row = {
      symbol: 'BTCUSDT',
      orderId: 'one-way',
      side: 'Sell',
      closedSize: '1',
      avgEntryPrice: '100',
      avgExitPrice: '110',
      closedPnl: '10',
      updatedTime: '1001',
    };
    // Variant closed-PnL aggregate path; canonical bybit's one-way join is in bybit.lifecycles.test.ts.
    const { exchange } = make('bybitdemo', {
      fetchClosedPositions: [row],
      fetchOrderHistory: [{ id: 'one-way', positionSide: 'both' }],
    });
    const records = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1, to: 2000 });
    expect(records).toHaveLength(1);
    expect(records[0].positionSide).toBe('both');
    expect(records).not.toHaveProperty('incomplete');
  });

  it('bybit refuses to present an unjoined history and propagates a failed row read', async () => {
    const failedOrders = make('hyrotrader', {
      fetchClosedPositions: [],
      fetchOrderHistory: new Error('down'),
    }).exchange;
    await expect(failedOrders.fetchHistoricalPositions({ account: 'a' })).rejects.toThrow(
      'bybit: could not read the order axis to resolve hedge legs',
    );
    const failedRows = make('bybitdemo', {
      fetchClosedPositions: new Error('bybit closed-PnL fetch failed: x'),
    }).exchange;
    await expect(failedRows.fetchHistoricalPositions({ account: 'a' })).rejects.toThrow(
      'bybit closed-PnL fetch failed: x',
    );
  });

  it('keeps the unaudited Hyro compatibility path on its existing two source axes', async () => {
    const { exchange, command } = make('hyrotrader', {
      fetchClosedPositions: [close('close', 2000)],
      fetchOrderHistory: [{ id: 'close', positionSide: 'both' }],
    });
    const records = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1000, to: 3000 });
    expect(records).toHaveLength(1);
    expect(records[0].realizedPnl).toBe(10);
    expect(command.mock.calls.map(([input]) => input.op)).toEqual(['fetchClosedPositions', 'fetchOrderHistory']);
  });

  it('okx maps known linear rows but marks an unresolved historical market incomplete', async () => {
    const linear = {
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
    const inverse = { ...linear, instId: 'BTC-USD-SWAP' };
    const unknown = { ...linear, instId: 'NOPE-USDT-SWAP' };
    const { exchange } = make('okxeu', { fetchClosedPositions: [linear, inverse, unknown] });
    const markets = [
      market({}),
      market({ id: 'BTC-USD-SWAP', symbol: 'BTCUSD', quote: 'USD', contractSize: 100, isInverse: true }),
    ];
    exchange.store.apply(
      nativeFixture(
        { markets },
        exchange.store.markets.map((row) => row.symbol),
      ),
    );
    const records = await exchange.fetchHistoricalPositions({ account: 'acct' });
    expect(records).toEqual([
      mapOkxPositionHistory(linear, {
        account: 'acct',
        toBase: (contracts) => contracts * 0.01,
        resolveSymbol: () => 'BTCUSDT',
        resolveSettleCurrency: () => 'USDT',
      }),
    ]);
    expect(historyCompletenessOf(records)).toEqual({ incomplete: true, reason: 'coverageGap' });
    // Keep the source rows/instId available without fabricating a normalized symbol or size.
    expect(await exchange.fetchClosedPositions({})).toEqual([linear, inverse, unknown]);
    expect(Object.getOwnPropertyDescriptor(records, 'incomplete')?.enumerable).toBe(false);
  });

  it('okx does not present an unresolved-only historical window as complete', async () => {
    const unknown = {
      instId: 'DELISTED-USDT-SWAP',
      direction: 'long',
      closeTotalPos: '3',
      openAvgPx: '40000',
      closeAvgPx: '41000',
      realizedPnl: '1.5',
      fee: '-0.1',
      cTime: '1709000000000',
      uTime: '1709500000000',
    };
    const { exchange } = make('okx', { fetchClosedPositions: [unknown] });
    const records = await exchange.fetchHistoricalPositions({ account: 'acct' });
    expect(records).toEqual([]);
    expect(historyCompletenessOf(records)).toEqual({ incomplete: true, reason: 'coverageGap' });
    expect(await exchange.fetchClosedPositions({})).toEqual([unknown]);
  });

  it('okx keeps known inverse rows outside the linear journal grade', async () => {
    const inverse = {
      instId: 'BTC-USD-SWAP',
      direction: 'long',
      closeTotalPos: '3',
      openAvgPx: '40000',
      closeAvgPx: '41000',
      realizedPnl: '1.5',
      fee: '-0.1',
      cTime: '1709000000000',
      uTime: '1709500000000',
    };
    const { exchange } = make('okx', { fetchClosedPositions: [inverse] });
    exchange.store.apply(
      nativeFixture(
        {
          markets: [market({ id: 'BTC-USD-SWAP', symbol: 'BTCUSD', quote: 'USD', contractSize: 100, isInverse: true })],
        },
        exchange.store.markets.map((row) => row.symbol),
      ),
    );
    const records = await exchange.fetchHistoricalPositions({ account: 'acct' });
    expect(records).toEqual([]);
    expect(historyCompletenessOf(records)).toBeUndefined();
  });

  it('blofin maps rows through its position adapter', async () => {
    const row = {
      positionId: 'p',
      historyId: '7',
      instId: 'BTC-USDT',
      positionSide: 'long',
      direction: 'long',
      openAveragePrice: '60000',
      closeAveragePrice: '61000',
      closePositions: '1',
      realizedPnl: '10',
      fee: '-0.1',
      fundingFee: '0',
      createTime: '1700000000000',
      updateTime: '1700000001000',
    };
    const { exchange } = make('blofin', { fetchClosedPositions: [row] });
    exchange.store.apply(
      nativeFixture(
        { markets: [market({ id: 'BTC-USDT' })] },
        exchange.store.markets.map((row) => row.symbol),
      ),
    );
    const records = await exchange.fetchHistoricalPositions({ account: 'acct' });
    expect(records).toEqual([
      mapBlofinPositionHistory(row, {
        account: 'acct',
        resolveSymbol: () => 'BTCUSDT',
        resolveSettleCurrency: () => 'USDT',
      }),
    ]);
    expect(records).toHaveLength(1);
  });

  it('bitunix maps the reported closed axis through its position adapter, as the TS venue', async () => {
    const { exchange, command } = make('bitunix', { fetchClosedPositions: BITUNIX_ROWS });
    exchange.store.apply(
      nativeFixture(
        { markets: [market({ id: 'BTC/USDT' }), market({ id: 'ETH/USDT', symbol: 'ETHUSDT', quote: 'USDC' })] },
        exchange.store.markets.map((row) => row.symbol),
      ),
    );
    const records = await exchange.fetchHistoricalPositions({ account: 'acct', from: 1, to: 2 });
    expect(command).toHaveBeenCalledWith(
      { op: 'fetchClosedPositions', symbol: undefined, from: 1, to: 2 },
      { report: false },
    );
    expect(records).toEqual(
      BITUNIX_ROWS.map((row) =>
        mapBitunixPositionHistory(row, {
          account: 'acct',
          resolveSettleCurrency: (s) => (s === 'ETHUSDT' ? 'USDC' : 'USDT'),
        }),
      ),
    );
    expect(records).toHaveLength(2);
    const ts = tsBitunix(BITUNIX_ROWS);
    ts.store.apply(
      nativeFixture(
        { markets: [market({ id: 'BTC/USDT' }), market({ id: 'ETH/USDT', symbol: 'ETHUSDT', quote: 'USDC' })] },
        ts.store.markets.map((row) => row.symbol),
      ),
    );
    expect(records).toEqual(await ts.fetchHistoricalPositions({ account: 'acct', from: 1, to: 2 }));
    ts.dispose();
  });

  it.each([
    ['bitget', false],
    ['bitgetusdc', false],
    ['bitgetinverse', false],
    ['hyperliquid', true],
    ['paradex', true],
  ] as const)('%s folds fills like TS (symbolScoped %s)', async (name, symbolScoped) => {
    const { exchange } = make(name, {});
    const fold = vi.spyOn(exchange as unknown as Fold, 'foldClosedPositionRecords').mockResolvedValue([]);
    await expect(exchange.fetchHistoricalPositions({ account: 'acct', from: 1, to: 2 })).resolves.toEqual([]);
    expect(fold).toHaveBeenCalledWith({ account: 'acct', from: 1, to: 2 }, { symbolScoped });
  });

  it('bybitinverse declares no journal path, as its TS venue', async () => {
    const { exchange } = make('bybitinverse', { fetchClosedPositions: [] });
    await expect(exchange.fetchHistoricalPositions({ account: 'a' })).rejects.toThrow(
      'no journal records path declared',
    );
  });
});

it.each([
  ['bybit', 'fetchClosedPositions'],
  ['bybit', 'fetchOrderHistory'],
  ['okx', 'fetchClosedPositions'],
  ['blofin', 'fetchClosedPositions'],
  ['bitunix', 'fetchClosedPositions'],
  ['woo', 'fetchOrderHistory'],
] as const)('%s preserves incomplete %s through an empty derived history', async (name, axis) => {
  const responses = { fetchClosedPositions: [], fetchOrderHistory: [] };
  Object.defineProperty(responses[axis], 'incomplete', { value: true });
  const { exchange } = make(name, responses);
  const rows = await exchange.fetchHistoricalPositions({ account: 'account', from: 1, to: 2 });
  expect(rows).toEqual([]);
  expect(rows).toHaveProperty('incomplete', true);
  expect(Object.getOwnPropertyDescriptor(rows, 'incomplete')?.enumerable).toBe(false);
});

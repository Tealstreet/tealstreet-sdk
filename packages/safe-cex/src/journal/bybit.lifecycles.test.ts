import type { Execution } from '../types';
import type { BybitExecutionEvidence } from './bybit.lifecycles';
import type { PositionRecord } from './position.types';

import { describe, expect, it, vi } from 'vitest';

import { historyCompletenessOf } from '../historyCompleteness';
import { OrderSide } from '../types';
import { reconstructBybitLifecycles } from './bybit.lifecycles';
import { aggregateBybitClosedLifecycles } from './bybit.position-adapter';

const fill = (id: string, orderId: string, timestamp: number, side: OrderSide): Execution => ({
  id,
  orderId,
  timestamp,
  symbol: 'BTCUSDT',
  side,
  qty: 1,
  price: side === OrderSide.Buy ? 100 : 110,
});
const fills = [
  fill('open-b', 'open-1', 10, OrderSide.Buy),
  fill('open-a', 'open-2', 10, OrderSide.Buy),
  fill('close-b', 'close-1', 20, OrderSide.Sell),
  fill('close-a', 'close-2', 20, OrderSide.Sell),
];
const rows = ['close-1', 'close-2'].map((orderId) => ({
  orderId,
  symbol: 'BTCUSDT',
  side: 'Sell',
  closedSize: '1',
  avgEntryPrice: '100',
  avgExitPrice: '110',
  closedPnl: '10',
  updatedTime: '20000',
}));
const resolveLeg = (): 'both' => 'both';
const evidence = (positionAfter: string): BybitExecutionEvidence => ({
  positionAfter,
  quantity: '1',
  symbol: 'BTCUSDT',
});
const positions = new Map<string, BybitExecutionEvidence>([
  ['open-b', evidence('1')],
  ['open-a', evidence('2')],
  ['close-b', evidence('1')],
  ['close-a', evidence('0')],
]);
/** Long after every read settled, unless a test says the close is fresh. */
const LATER = 10 * 60 * 60_000;
const fold = (
  source: Execution[],
  closed: Record<string, unknown>[] = rows,
  anchors: ReadonlyMap<string, BybitExecutionEvidence> = positions,
  now = LATER,
  more: { from?: number; to?: number; onOverfullOrder?: () => void } = {},
) =>
  aggregateBybitClosedLifecycles(closed, {
    account: 'account',
    resolveSettleCurrency: () => 'USDT',
    resolveLeg,
    now,
    ...more,
    ...reconstructBybitLifecycles(source, resolveLeg, anchors),
  });

describe('Bybit fills-proven lifecycle membership', () => {
  it('keeps identity stable when same-direction fills arrive reversed at equal timestamps', () => {
    const forward = fold(fills);
    const reversed = fold([...fills].reverse());
    expect(forward).toHaveLength(1);
    expect(reversed[0].key).toBe(forward[0].key);
    expect(forward[0]).toMatchObject({ closedSize: 2, realizedPnl: 20, closeCount: 2 });
  });

  it('deduplicates repeated native executions and close events before summing money', () => {
    expect(fold([...fills, ...fills], [...rows, ...rows])).toEqual(fold(fills));
  });

  const perOrder = [
    { closingOrderIds: ['close-1'], closedSize: 1, realizedPnl: 10, closeCount: 1, openedAt: undefined },
    { closingOrderIds: ['close-2'], closedSize: 1, realizedPnl: 10, closeCount: 1, openedAt: undefined },
  ];
  const expectPerOrder = (records: PositionRecord[]) => {
    expect(records).toHaveLength(perOrder.length);
    expect(records).toMatchObject(perOrder);
    expect(new Set(records.map(({ key }) => key)).size).toBe(perOrder.length);
    expect(historyCompletenessOf(records)).toBeUndefined();
  };

  it('names every closing order of the position it publishes', () => {
    expect(fold(fills)[0]).toMatchObject({ closingOrderIds: ['close-1', 'close-2'], provenance: 'reported' });
  });

  it('shows each close when opposing fills share a native timestamp', () => {
    expectPerOrder(fold(fills.map((item) => ({ ...item, timestamp: 10 }))));
  });

  it('waits for a closing row that may still arrive, then values the position from its fills', () => {
    const fresh = fold(fills, rows.slice(0, 1), positions, 20_000 + 60_000);
    expect(fresh).toHaveLength(1);
    expect(fresh[0].closingOrderIds).toEqual(['close-1']);
    expect(historyCompletenessOf(fresh)).toEqual({ incomplete: true, reason: 'unresolvedLifecycle' });
    const settled = fold(fills, rows.slice(0, 1));
    expect(settled).toHaveLength(1);
    expect(settled[0]).toMatchObject({ closedSize: 2, realizedPnl: 20, provenance: 'derived', openedAt: 10_000 });
    expect(settled[0].key).toBe(fold(fills)[0].key);
    expect(historyCompletenessOf(settled)).toBeUndefined();
  });

  it('shows a partial close of a position that is still open', () => {
    const records = fold(fills.slice(0, 3), rows.slice(0, 1));
    expect(records).toMatchObject([perOrder[0]]);
    expect(historyCompletenessOf(records)).toBeUndefined();
  });

  it('shows each close when the opening fills are absent', () => {
    expectPerOrder(fold(fills.slice(2)));
  });

  it('does not treat a missing order-leg join as proven one-way mode', () => {
    expect(reconstructBybitLifecycles(fills, () => undefined, positions).lifecycles).toEqual([]);
  });

  it('shows each close when no native post-trade anchor exists, once the log has had time to catch up', () => {
    expectPerOrder(fold(fills, rows, new Map()));
    const fresh = fold(fills, rows, new Map(), 20_000 + 60_000);
    expect(fresh).toEqual([]);
    expect(historyCompletenessOf(fresh)?.incomplete).toBe(true);
  });

  it('does not count an add and a partial close of a pre-window position as a round trip', () => {
    const source = [fill('add', 'add', 10, OrderSide.Buy), fill('partial', 'close-1', 20, OrderSide.Sell)];
    const anchors = new Map([
      ['add', evidence('2')],
      ['partial', evidence('1')],
    ]);
    expect(fold(source, rows.slice(0, 1), anchors)).toMatchObject([perOrder[0]]);
  });

  it('shows each close rather than inventing a flat boundary from inconsistent anchors', () => {
    expectPerOrder(fold(fills, rows, new Map([...positions, ['close-a', evidence('5')]])));
  });

  it('keeps the newest version of a repeated closing row and ignores one outside the window', () => {
    const older = { ...rows[0], closedSize: '0.5', closedPnl: '5', updatedTime: '19000' };
    expect(fold(fills, [older, ...rows])).toEqual(fold(fills));
  });

  describe('several closed-PnL rows of one order (Bybit may write one per order or one per partial close)', () => {
    // A take profit of 1 that fills in halves, on a position whose opening is never found.
    const part = (createdTime: number, size: string, more = {}) => ({
      ...rows[0],
      orderId: 'tp',
      qty: '1',
      closedSize: size,
      closedPnl: String(10 * Number(size)),
      createdTime: String(createdTime),
      updatedTime: String(createdTime),
      ...more,
    });
    const first = part(20_000, '0.5');
    const second = part(30_000, '0.5');
    const alone = (closed: Record<string, unknown>[], more = {}) => fold([], closed, new Map(), LATER, more);

    it('keeps only the newest version of one close, whichever comes first', () => {
      const newer = part(20_000, '1', { updatedTime: '30000' });
      for (const versions of [
        [first, newer],
        [newer, first],
      ]) {
        const records = alone(versions);
        expect(records).toMatchObject([{ closedSize: 1, realizedPnl: 10, closedAt: 30_000 }]);
        expect(records[0].key).toBe(alone([first])[0].key);
      }
    });

    it('keeps both separate closes, each with its own key', () => {
      const onOverfullOrder = vi.fn();
      const records = alone([second, first], { onOverfullOrder });
      expect(records).toMatchObject([
        { closedSize: 0.5, realizedPnl: 5, closedAt: 20_000, closingOrderIds: ['tp'], venueId: 'tp' },
        { closedSize: 0.5, realizedPnl: 5, closedAt: 30_000, closingOrderIds: ['tp'], venueId: 'tp' },
      ]);
      expect(new Set(records.map(({ key }) => key)).size).toBe(2);
      expect(historyCompletenessOf(records)).toBeUndefined();
      expect(onOverfullOrder).not.toHaveBeenCalled();
    });

    it('keeps the newest when separate rows would close more than the order', () => {
      const onOverfullOrder = vi.fn();
      const records = alone([part(30_000, '1'), first], { onOverfullOrder });
      expect(records).toMatchObject([{ closedSize: 1, realizedPnl: 10, closedAt: 30_000 }]);
      expect(onOverfullOrder).toHaveBeenCalledOnce();
    });

    it.each([undefined, '', '0'])('keeps both when the order size is unknown: %j', (qty) => {
      expect(alone([part(20_000, '0.5', { qty }), part(30_000, '1', { qty })])).toHaveLength(2);
    });

    it('gives the same keys on a replay and in overlapping windows', () => {
      const early = alone([first], { from: 0, to: 25_000 });
      const both = alone([first, second, first], { from: 15_000, to: 35_000 });
      expect(alone([first], { from: 0, to: 25_000 })).toEqual(early);
      expect(both).toHaveLength(2);
      expect(both[0]).toEqual(early[0]);
    });

    describe('inside a proven position', () => {
      const source = [
        fill('open', 'open', 10, OrderSide.Buy),
        { ...fill('tp-1', 'tp', 20, OrderSide.Sell), qty: 0.5 },
        { ...fill('tp-2', 'tp', 30, OrderSide.Sell), qty: 0.5 },
      ];
      const anchors = new Map([
        ['open', evidence('1')],
        ['tp-1', { ...evidence('0.5'), quantity: '0.5' }],
        ['tp-2', { ...evidence('0'), quantity: '0.5' }],
      ]);

      it('sums both closes into the one position', () => {
        const records = fold(source, [first, second], anchors);
        expect(records).toMatchObject([
          { closedSize: 1, realizedPnl: 10, closeCount: 2, closingOrderIds: ['tp'], provenance: 'reported' },
        ]);
        expect(records[0].openedAt).toBe(10_000);
      });

      it('waits for the second row while it may still arrive', () => {
        const fresh = fold(source, [first], anchors, 30_000 + 60_000);
        expect(fresh).toMatchObject([{ closedSize: 0.5, closingOrderIds: ['tp'], openedAt: undefined }]);
        expect(historyCompletenessOf(fresh)).toEqual({ incomplete: true, reason: 'unresolvedLifecycle' });
      });
    });
  });

  it('takes the close reason from the last close, and the venue id from the first', () => {
    const records = fold(fills, [
      { ...rows[0], execType: 'BustTrade', updatedTime: '20001' },
      { ...rows[1], execType: 'Trade', updatedTime: '20000' },
    ]);
    expect(records).toMatchObject([{ closeReason: 'liquidation', venueId: 'close-2' }]);
  });

  it('splits a one-way flip into two positions with their own sizes', () => {
    const source = [
      fill('open', 'open', 10, OrderSide.Buy),
      { ...fill('flip', 'flip', 20, OrderSide.Sell), qty: 3 },
      { ...fill('cover', 'cover', 30, OrderSide.Buy), qty: 2 },
    ];
    const records = fold(
      source,
      [
        { ...rows[0], orderId: 'flip' },
        {
          ...rows[0],
          orderId: 'cover',
          side: 'Buy',
          closedSize: '2',
          avgEntryPrice: '110',
          avgExitPrice: '100',
          closedPnl: '20',
          updatedTime: '30000',
        },
      ],
      new Map([
        ['open', evidence('1')],
        ['flip', { ...evidence('-2'), quantity: '3' }],
        ['cover', { ...evidence('0'), quantity: '2' }],
      ]),
    );
    expect(records).toMatchObject([
      { side: 'long', closedSize: 1, realizedPnl: 10, closingOrderIds: ['flip'] },
      { side: 'short', closedSize: 2, realizedPnl: 20, closingOrderIds: ['cover'] },
    ]);
    expect(historyCompletenessOf(records)).toBeUndefined();
  });

  describe('one resting order that closes two positions', () => {
    // Long 1 at 100, the resting sell of 2 fills 1; long 1 again at 104, the same sell fills the rest.
    const source = [
      { ...fill('open-1', 'open-1', 10, OrderSide.Buy), commission: 0.1 },
      { ...fill('rest-1', 'resting', 20, OrderSide.Sell), commission: 0.2 },
      { ...fill('open-2', 'open-2', 30, OrderSide.Buy), price: 104, commission: 0.3 },
      { ...fill('rest-2', 'resting', 40, OrderSide.Sell), commission: 0.4 },
    ];
    const row = {
      ...rows[0],
      orderId: 'resting',
      closedSize: '2',
      avgEntryPrice: '102',
      closedPnl: '15',
      updatedTime: '40000',
    };
    const anchors = new Map(source.map(({ id }, index) => [id ?? '', evidence(index % 2 === 0 ? '1' : '0')]));

    it('gives each position its own share of that order', () => {
      const records = fold(source, [row], anchors);
      expect(records).toMatchObject([
        { closedSize: 1, avgEntryPrice: 100, realizedPnl: 10, closingOrderIds: ['resting'], provenance: 'derived' },
        { closedSize: 1, avgEntryPrice: 104, realizedPnl: 6, closingOrderIds: ['resting'], provenance: 'derived' },
      ]);
      expect(records[0].fees).toBeCloseTo(0.3, 10);
      expect(records[1].fees).toBeCloseTo(0.7, 10);
      expect(historyCompletenessOf(records)).toBeUndefined();
    });

    it('shows the order once while one of the two positions is still open', () => {
      const open = [...source.slice(0, 2), { ...source[2], qty: 2 }, source[3]];
      const sizes = new Map([...anchors, ['open-2', { ...evidence('2'), quantity: '2' }], ['rest-2', evidence('1')]]);
      expect(fold(open, [row], sizes)).toMatchObject([
        { closedSize: 2, closingOrderIds: ['resting'], realizedPnl: 15 },
      ]);
    });
  });
});

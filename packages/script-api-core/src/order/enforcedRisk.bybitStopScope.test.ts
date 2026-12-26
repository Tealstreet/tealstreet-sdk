import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';

import { BybitExchange } from '@tealstreet/safe-cex/src/__tests__/reference/bybit/bybit.exchange';
import { OrderStopScope, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideStopEdit, readEnforcedRiskBudget } from './enforcedRisk';
import { enforcedRiskBook, LINEAR_BTCUSDT, openPosition } from './enforcedRisk.fixtures';

/**
 * TEAL-528 end to end: native Bybit rows normalized by the reference adapter, not hand-built scopes, reach the gate.
 * Held 1@100, a stop at 80, a sized stop at 85 moved to 95, and a bare entry for 1 at 90 (mirrored for a short).
 * A Full or Partial 80 cancels when the moved stop flattens the position, so the bare entry fills unstopped.
 */
const bybit = new BybitExchange(
  'bybit',
  { key: 'key', secret: 'secret', testnet: false } as any,
  { subscribe: () => {}, markets: [], marketsBySymbol: {}, tickersBySymbol: {}, orders: [], positions: [] } as any,
);

const nativeRow = (fields: Record<string, unknown>) => ({
  symbol: 'BTCUSDT',
  orderType: 'Market',
  orderStatus: 'Untriggered',
  price: '0',
  cumExecQty: '0',
  timeInForce: 'GTC',
  triggerBy: 'LastPrice',
  ...fields,
});

const [WHOLE, PARTIAL, STANDALONE] = ['Full', 'Partial', 'standalone'] as const;

describe('enforced risk reads Bybit stop scope from normalized rows (TEAL-528)', () => {
  for (const side of [PositionSide.Long, PositionSide.Short]) {
    const isLong = side === PositionSide.Long;
    const at = (value: number) => (isLong ? value : 200 - value);
    const closing = isLong ? 'Sell' : 'Buy';
    const stop80 = {
      [WHOLE]: { stopOrderType: 'StopLoss', tpslMode: 'Full', qty: '0', scope: OrderStopScope.Position },
      [PARTIAL]: { stopOrderType: 'PartialStopLoss', tpslMode: 'Partial', qty: '1', scope: OrderStopScope.Position },
      [STANDALONE]: { stopOrderType: 'Stop', tpslMode: undefined, qty: '0', scope: OrderStopScope.Standalone },
    };

    it.each([WHOLE, PARTIAL, STANDALONE])(`${side}: a %s stop at 80`, (mode) => {
      const { scope, ...fields } = stop80[mode];
      const [first] = bybit.mapOrder(
        nativeRow({
          orderId: 'first',
          side: closing,
          leavesQty: fields.qty,
          triggerPrice: String(at(80)),
          reduceOnly: true,
          closeOnTrigger: true,
          ...fields,
        }),
      );
      expect(first.extra?.stopScope).toBe(scope);
      const [sized] = bybit.mapOrder(
        nativeRow({
          orderId: 'sized',
          side: closing,
          stopOrderType: 'Stop',
          qty: '1',
          leavesQty: '1',
          triggerPrice: String(at(85)),
          reduceOnly: true,
          closeOnTrigger: true,
        }),
      );
      expect(sized.extra?.stopScope).toBe(OrderStopScope.Standalone);
      const [bare] = bybit.mapOrder(
        nativeRow({
          orderId: 'bare',
          side: isLong ? 'Buy' : 'Sell',
          orderType: 'Limit',
          orderStatus: 'New',
          price: String(at(90)),
          qty: '1',
          leavesQty: '1',
        }),
      );
      expect(bare.extra?.stopScope).toBeUndefined();

      const book = {
        ...enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 1, 100)],
          orders: [first, sized, bare],
        }),
        bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
      };
      const decision = decideStopEdit(
        book,
        side,
        { orderId: 'sized', fromPrice: at(85), toPrice: at(95), fromNativeSize: 1, toNativeSize: 1, reduceOnly: true },
        'refuse',
      );
      const positionScoped = scope === OrderStopScope.Position;
      // A position stop is gone once the moved stop flattens: the bare 90 fills with no stop. Standalone 80 closes it at 10.
      expect(decision.kind).toBe(positionScoped ? 'refuse' : 'allow');
      const after = {
        ...book,
        orders: book.orders.map((order) => (order.id === 'sized' ? { ...order, price: at(95) } : order)),
      };
      expect(readEnforcedRiskBudget(after, side)?.committedLoss).toBe(positionScoped ? Infinity : 15);
    });
  }
});

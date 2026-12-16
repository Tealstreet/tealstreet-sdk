import type { Family } from './families';
import type { BookSpec } from './book';
import type { Market, Order, Position } from '@tealstreet/safe-cex/src/types';
import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { autoStopOpening } from '../../../../packages/script-api-core/src/order/enforcedRisk';
import { buildBook } from './book';
import fixtures from './minimumStopDistanceCases.json';

// Inputs only: the real TS policy produces every expected output, including while its NX companion is pending.
const draws = fixtures.ticks.flatMap((tick) =>
  fixtures.offsets.flatMap((offset) =>
    [PositionSide.Long, PositionSide.Short].flatMap((side) =>
      fixtures.scenes.map((scene) => ({ tick, offset, side, ...scene })),
    ),
  ),
);

export const MINIMUM_STOP_DISTANCE_FAMILIES: Record<string, Family> = {
  autoStopMinimumDistance: {
    cases: draws.length,
    input: (_rng, index) => {
      const { tick, offset, side, requestedSize, lot } = draws[index % draws.length];
      const reference = Math.max(100, tick * 20_000) + offset * tick;
      const policy = {
        kind: 'enforced' as const,
        maxLoss: { kind: 'amount' as const, value: reference * 0.05 },
        bufferBps: 0,
        minStopDistancePct: 0.5,
      };
      const book: BookSpec = {
        ctx: {
          market: {
            symbol: 'BTCUSDT',
            base: 'BTC',
            quote: 'USDT',
            precision: { price: tick, amount: lot },
            contractSize: 1,
            isInverse: false,
            takerFee: 0,
          } as Market,
          balanceInQuote: true,
        },
        policy,
        adjustedBalance: 10_000,
        positions: [
          {
            symbol: 'BTCUSDT',
            side,
            entryPrice: reference,
            notional: reference,
            contracts: 1,
            positionMode: PositionMode.OneWay,
            extra: { contractsNative: 1 },
          } as Position,
        ],
        positionsLoaded: true,
        orders: [
          {
            id: 'auto',
            status: OrderStatus.Open,
            symbol: 'BTCUSDT',
            type: OrderType.StopLoss,
            side: side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
            price: reference * (side === PositionSide.Long ? 0.95 : 1.05),
            amount: 0,
            filled: 0,
            remaining: 0,
            reduceOnly: true,
            lastUpdate: 0,
          } as Order,
        ],
        hooks: { nativeRemaining: {} },
        referencePrice: reference,
        lotStep: lot,
        farthestBrackets: {},
        reduceOnlyMarket: true,
        attachedStopOnResting: true,
      };
      return {
        book,
        side,
        legs: [{ price: reference, nativeSize: requestedSize, marketFilled: true }],
        options: { stopOrderId: 'auto' },
      };
    },
    run: ({ book, side, legs, options }: { book: BookSpec; side: PositionSide; legs: never; options: never }) =>
      autoStopOpening(buildBook(book), side, legs, options),
  },
};

import type { Order } from '../generated/Order';
import type { StoreData } from '../generated/StoreData';
import type { Market } from '../types';

import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { describe, expect, it } from 'vitest';

import { Frame } from '@tealstreet/safe-cex-wasm/wire';
import { nativeFixture } from '../__tests__/cutover/nativeFixture';
import { formatOrderBaseSize } from '../../../cli-core/src/utils/formatBaseSize';
import {
  decideStopEdit,
  isWorkingOpeningOrder,
  readEnforcedRiskBudget,
} from '../../../script-api-core/src/order/enforcedRisk';
import {
  enforcedRiskBook,
  limitEntry,
  LINEAR_BTCUSDT,
  openPosition,
  stopOrder,
} from '../../../script-api-core/src/order/enforcedRisk.fixtures';
import { OrderRejectReason } from '../generated/OrderRejectReason';
import { OrderSide } from '../generated/OrderSide';
import { OrderStatus } from '../generated/OrderStatus';
import { OrderStopScope } from '../generated/OrderStopScope';
import { OrderStopTriggerType } from '../generated/OrderStopTriggerType';
import { PositionMode } from '../generated/PositionMode';
import { PositionSide } from '../generated/PositionSide';
import { FrameStore } from './frameStore';
import { readOrderFrame } from './orderFrames';

const sdk = resolve(__dirname, '../../../../sdk-rs');
const frames: number[][] = JSON.parse(
  process.env.ORDER_OUTPUT_FIXTURE
    ? readFileSync(process.env.ORDER_OUTPUT_FIXTURE, 'utf8')
    : execFileSync(
        'cargo',
        [
          'run',
          '-j',
          '2',
          '--locked',
          '-p',
          'safe-cex-engine',
          '--manifest-path',
          resolve(sdk, 'Cargo.toml'),
          '--example',
          'order_output_fixture',
          '--quiet',
        ],
        { env: { ...process.env, CARGO_BUILD_JOBS: '2' }, maxBuffer: 4 * 1024 * 1024 },
      ).toString(),
);
const frame = (bytes: number[]) => new Frame(Uint8Array.from(bytes).buffer);

function required<T>(value: T | undefined | null, label: string): T {
  if (value === undefined || value === null) throw new Error(`Expected ${label}`);
  return value;
}

const orders = (input: Frame) => required(input.orders(), 'native order table');
const decodedOrders = (input: Frame, store: FrameStore) => required(readOrderFrame(input, store), 'decoded orders');
const profiles: [number, number[]][] = frames.slice(0, 7).map((bytes, index) => [index, bytes]);

describe('Rust Order output through the packed frame and FrameStore consumer', () => {
  it('materializes placement units in Rust before the JS decoder sees them', () => {
    const nativePlacement = orders(frame(frames[1]));
    expect(required(nativePlacement.remainingNative, 'remainingNative column')[0]).toBe(7);
    expect(required(nativePlacement.filledInPlacementUnits, 'filledInPlacementUnits column')[0]).toBe(3);
    const contractCount = orders(frame(frames[4]));
    expect(required(contractCount.remainingNative, 'remainingNative column')[0]).toBe(7);
    expect(required(contractCount.filledInPlacementUnits, 'filledInPlacementUnits column')[0]).toBe(3);
    expect(required(orders(frame(frames[2])).remainingNotional, 'remainingNotional column')[1]).toBe(700);
  });

  it('does not recreate absent native quantities from base sizes', () => {
    const input = frame(frames[4]);
    const table = orders(input);
    required(table.remainingNative, 'remainingNative column')[0] = NaN;
    required(table.filledInPlacementUnits, 'filledInPlacementUnits column')[0] = NaN;
    const row = decodedOrders(input, new FrameStore())[0];
    expect(row.extra).toBeUndefined();
    expect(row.remaining).toBe(0.7);
    expect(row.filled).toBe(0.3);
  });

  it('refuses missing required enums and malformed optional numbers', () => {
    const missing = frame(frames[0]);
    orders(missing).enums[0] |= 255;
    expect(() => readOrderFrame(missing, new FrameStore())).toThrow('missing Order enum');
    const malformed = frame(frames[0]);
    required(orders(malformed).remainingNative, 'remainingNative column')[0] = Infinity;
    expect(() => readOrderFrame(malformed, new FrameStore())).toThrow('invalid Order optional number');
  });

  it.each(profiles)('preserves exact extras, absent/zero triggers and terminal identity for profile %i', (_, bytes) => {
    const store = new FrameStore();
    const rows = decodedOrders(frame(bytes), store);
    const [ordinary, exact, terminal] = rows;
    const ordinaryExtras = [
      undefined,
      { remainingNative: 7, filledInPlacementUnits: 3 },
      { remainingNative: 7 },
      { remainingNative: 9.7 },
      { remainingNative: 7, filledInPlacementUnits: 3 },
      undefined,
      undefined,
    ];
    expect(ordinary.extra).toEqual(ordinaryExtras[_]);
    expect(ordinary).not.toHaveProperty('takeProfit');
    expect(ordinary).not.toHaveProperty('stopLoss');
    expect(ordinary).not.toHaveProperty('close');
    expect(exact).toMatchObject({
      id: 'exact',
      parentId: 'parent',
      clientOrderId: 'client',
      close: false,
      takeProfit: 0,
      stopLoss: 0,
      triggerType: OrderStopTriggerType.MarkPrice,
      slTriggerType: OrderStopTriggerType.MarkPrice,
      extra: {
        stopScope: 'position',
        remainingNative: 7,
        filledInPlacementUnits: 3,
        remainingNotional: 700,
        conditionalOrderPrice: 0,
        rejectReason: OrderRejectReason.PostOnly,
      },
    });
    expect(terminal.status).toBe(OrderStatus.Canceled);
    expect(terminal.extra?.stopScope).toBe('standalone');
    // TEAL-1640: inverse rows with an exact count are published in coins, 7 contracts of 0.1 at a price of 95
    const exactLeft = _ === 2 || _ === 6 ? 0.00736842 : 0.7;
    expect(rows.map((order) => [order.amount, order.filled, order.remaining])).toEqual([
      [10, 0.3, 0.7],
      [10, 0.3, exactLeft],
      [10, 0.3, exactLeft],
    ]);
    store.apply(
      nativeFixture(
        { orders: rows },
        store.markets.map((row) => row.symbol),
      ),
    );
    expect(JSON.parse(JSON.stringify(store.data)).orders).toEqual(rows);
    const buffer = Uint8Array.from(bytes).buffer;
    const transferred = structuredClone(buffer, { transfer: [buffer] });
    expect(buffer.byteLength).toBe(0);
    expect(readOrderFrame(new Frame(transferred), new FrameStore())).toEqual(rows);
  });

  it("publishes a venue's own no-stop-loss as an own undefined stopLoss, never beside a price (TEAL-963)", () => {
    const [bare, priced] = decodedOrders(frame(frames[8]), new FrameStore());
    expect(Object.hasOwn(bare, 'stopLoss')).toBe(true);
    expect(bare.stopLoss).toBeUndefined();
    expect(bare).not.toHaveProperty('extra');
    expect(priced.stopLoss).toBe(90);
    expect(Object.hasOwn(structuredClone(bare), 'stopLoss')).toBe(true);
    expect([0, 1].map((i) => orders(frame(frames[8])).stopLossAbsent?.(i))).toEqual([true, false]);
    // rows without the bit keep omitting an absent stopLoss
    for (const row of decodedOrders(frame(frames[0]), new FrameStore())) {
      if (row.stopLoss === undefined) expect(Object.hasOwn(row, 'stopLoss')).toBe(false);
    }
  });

  it('publishes the hedge leg a row names, and nothing for a one-way row (TEAL-487)', () => {
    const store = new FrameStore();
    const rows = decodedOrders(frame(frames[9]), store);
    expect(rows.map((row) => [row.id, row.side, row.reduceOnly, row.positionSide])).toEqual([
      ['longTp', OrderSide.Sell, false, PositionSide.Long],
      ['shortTp', OrderSide.Buy, false, PositionSide.Short],
      ['oneway', OrderSide.Sell, false, undefined],
    ]);
    expect(Object.hasOwn(rows[2], 'positionSide')).toBe(false);
    store.apply(nativeFixture({ orders: rows }, ['BTCUSDT']));
    expect(store.orders.map((row) => row.positionSide)).toEqual([PositionSide.Long, PositionSide.Short, undefined]);
  });

  it.each([PositionSide.Long, PositionSide.Short])(
    "a %s leg's take profit from the engine does not block tightening the other leg's stop (TEAL-487)",
    (leg) => {
      const isLong = leg === PositionSide.Long;
      const other = isLong ? PositionSide.Short : PositionSide.Long;
      const at = (price: number) => (isLong ? price : 120_000 - price);
      const legOf = (order: Order) => order.positionSide;
      const rows = decodedOrders(frame(frames[9]), new FrameStore());
      const closer = required(
        rows.find((row) => row.id === (isLong ? 'longTp' : 'shortTp')),
        'hedge closer',
      );
      expect(isWorkingOpeningOrder(closer, closer.side, legOf)).toBe(false);
      const hedged = { positionMode: PositionMode.Hedged };
      const book = {
        ...enforcedRiskBook({
          positions: [
            openPosition(leg, 0.05, 60_000, LINEAR_BTCUSDT, hedged),
            openPosition(other, 0.05, 60_000, LINEAR_BTCUSDT, hedged),
          ],
          orders: [
            stopOrder(leg, at(59_500), 0, { id: 'legStop' }),
            stopOrder(other, at(60_800), 0, { id: 'otherStop' }),
            closer,
          ],
          plannedStops: isLong ? { short: 60_300 } : { long: 59_700 },
        }),
        legOf,
      };
      const edit = { orderId: 'otherStop', fromPrice: at(60_800), toPrice: at(60_300) };
      expect(decideStopEdit(book, other, edit, 'refuse')).toEqual({ kind: 'allow' });
      // the same row without its leg is still read as an entry, as an older server's is
      const { positionSide: _leg, ...unnamed } = closer;
      const older = { ...book, orders: [...book.orders.slice(0, 2), unnamed] };
      expect(decideStopEdit(older, other, edit, 'refuse')).toMatchObject({ kind: 'refuse' });
    },
  );

  it('keeps native Partial quantity separate from its position lifetime in the risk walk', () => {
    const partial = decodedOrders(frame(frames[0]), new FrameStore())[1];
    expect(partial.close).toBe(false);
    expect(partial.reduceOnly).toBe(true);
    const size = required(partial.extra?.remainingNative, 'Partial native quantity');
    const book = enforcedRiskBook({
      market: { ...LINEAR_BTCUSDT, takerFee: 0 },
      bufferBps: 0,
      referencePrice: 100,
      maxLoss: { kind: 'amount', value: 1000 },
      positions: [openPosition(PositionSide.Long, 2 * size, 100)],
      orders: [
        partial,
        stopOrder(PositionSide.Long, 80, 0, { close: true, extra: { stopScope: OrderStopScope.Position } }),
        limitEntry(PositionSide.Long, 90, size),
      ],
    });
    expect(readEnforcedRiskBudget({ ...book, bracketStopOf: () => null }, PositionSide.Long)?.committedLoss).toBe(
      35 * size,
    );
  });

  it('preserves explicit inverse-native remaining without market metadata', () => {
    const rows = readOrderFrame(frame(frames[7]), new FrameStore());
    if (!rows) throw new Error('Expected native order rows');
    expect(rows[1].extra?.remainingNative).toBe(7);
    expect(rows[0].extra?.remainingNative).toBe(9.7);
  });

  it('feeds generated orders into real mutation consumers without losing exact leaves or zero stops', () => {
    const store = new FrameStore();
    const rows = decodedOrders(frame(frames[4]), store);
    (() => {
      const incoming: StoreData['orders'] = rows;
      return store.apply(
        nativeFixture(
          {
            orders: [
              ...store.orders.map((row) => {
                const change = incoming.find((item) => item.id === row.id);
                return change ? { ...row, ...change } : row;
              }),
              ...incoming.filter((row) => !store.orders.some((old) => old.id === row.id)),
            ],
          },
          store.markets.map((row) => row.symbol),
        ),
      );
    })();
    (() => {
      const target = rows[1];
      const changes: Partial<StoreData['orders'][number]> = { stopLoss: 0 };
      return store.apply(
        nativeFixture(
          { orders: store.orders.map((row) => (row.id === target.id ? { ...row, ...changes } : row)) },
          store.markets.map((row) => row.symbol),
        ),
      );
    })();
    const result: Order | undefined = store.orders.find((order) => order.id === 'exact');
    expect(result?.extra?.remainingNative).toBe(7);
    expect(result?.stopLoss).toBe(0);
    expect(result?.parentId).toBe('parent');
    // CLI must use the reported inverse notional instead of the base remainder.
    const market: Market = {
      reduceOnlyMarket: false,
      id: 'BTC',
      symbol: 'BTC',
      base: 'BTC',
      quote: 'USD',
      active: true,
      isInverse: true,
      precision: { amount: 1, price: 1 },
      limits: { amount: { min: 1, max: 100 }, leverage: { min: 1, max: 10 } },
    };
    expect(formatOrderBaseSize({ ...rows[1], price: 100 }, market)).toBe('7.00');
    expect(Object.values(OrderStatus)).toEqual(['open', 'closed', 'canceled', 'creating', 'updating', 'canceling']);
  });
});

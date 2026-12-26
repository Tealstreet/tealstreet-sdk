import type { Family } from './families';
import type { Rng } from './generate';
import type { BookSpec } from './book';

import {
  OrderSide,
  OrderStatus,
  OrderStopScope,
  OrderType,
  PositionMode,
  PositionSide,
} from '@tealstreet/safe-cex/src/types';
import { decideOpeningAmend, decideStopEdit } from '../../../../packages/script-api-core/src/order/enforcedRisk';
import { buildBook } from './book';
import { genBook } from './generate';

const stopInput = (rng: Rng) => {
  const book = rng.chance(0.6) ? amendBook(rng) : genBook(rng);
  const side = book.positions[0]?.side ?? rng.pick([PositionSide.Long, PositionSide.Short]);
  const entrySide = side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell;
  const rows = book.orders.filter((row) => row.side !== entrySide && row.type !== OrderType.Limit);
  const row = rows.length ? rng.pick(rows) : undefined;
  const reference = book.referencePrice ?? 100;
  const fromPrice = row?.price ?? reference * (side === PositionSide.Long ? 0.95 : 1.05);
  const oldSize = row?.amount === 0 || row?.close ? 'whole' : row?.remaining;
  return {
    book,
    side,
    edit: {
      orderId: row?.id ?? 'missing',
      fromPrice,
      toPrice: rng.chance(0.03) ? rng.pick([0, NaN, -1]) : fromPrice * rng.range(0.8, 1.2),
      ...(rng.chance(0.6)
        ? {
            fromNativeSize: oldSize,
            toNativeSize: rng.chance(0.3)
              ? oldSize
              : rng.chance(0.2)
                ? 'whole'
                : rng.int(0, 100) * book.ctx.market.precision.amount,
          }
        : {}),
      ...(row?.reduceOnly ? { reduceOnly: true } : {}),
    },
    mode: rng.pick(['snap', 'refuse']),
  };
};

const openingInput = (rng: Rng) => {
  const book = rng.chance(0.6) ? amendBook(rng) : genBook(rng);
  const rows = book.orders.filter((row) => !row.reduceOnly && row.status === OrderStatus.Open);
  const row = rows.length ? rng.pick(rows) : undefined;
  return {
    book,
    amend: {
      orderId: row?.id ?? 'missing',
      toPrice: (row?.price ?? book.referencePrice ?? 100) * rng.pick([1, 1, 0.9, 0.98, 1.02, 1.1]),
      toNativeSize: (row?.remaining ?? book.ctx.market.precision.amount) * rng.pick([0, 0.5, 1, 2, 10]),
      ...(rng.chance(0.15) ? { toLimitPrice: row?.price } : {}),
    },
    mode: rng.pick(['snap', 'refuse']),
  };
};

export const AMEND_FAMILIES: Record<string, Family> = {
  decideStopCloser: {
    cases: 1200,
    input: (rng) => stopCloserInput(rng),
    run: ({ book, side, edit, mode }: { book: BookSpec; side: PositionSide; edit: never; mode: never }) =>
      decideStopEdit(buildBook(book), side, edit, mode),
  },
  decideStopLimitCross: {
    cases: 800,
    input: (rng) => stopLimitCrossInput(rng),
    run: ({ book, side, edit, mode }: { book: BookSpec; side: PositionSide; edit: never; mode: never }) =>
      decideStopEdit(buildBook(book), side, edit, mode),
  },
  decideStopSmaller: {
    cases: 1200,
    input: (rng) => stopSmallerInput(rng),
    run: ({ book, side, edit, mode }: { book: BookSpec; side: PositionSide; edit: never; mode: never }) =>
      decideStopEdit(buildBook(book), side, edit, mode),
  },
  decideStopEdit: {
    cases: 2000,
    input: stopInput,
    run: ({ book, side, edit, mode }: { book: BookSpec; side: PositionSide; edit: never; mode: never }) =>
      decideStopEdit(buildBook(book), side, edit, mode),
  },
  decideOpeningAmend: {
    cases: 2000,
    input: openingInput,
    run: ({ book, amend, mode }: { book: BookSpec; amend: never; mode: never }) =>
      decideOpeningAmend(buildBook(book), amend, mode),
  },
};

const stopCloserInput = (rng: Rng) => {
  const drawn = amendBook(rng);
  const side = drawn.positions[0].side;
  const isLong = side === PositionSide.Long;
  const at = (price: number) => (isLong ? price : 200 - price);
  const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
  const immediate = rng.chance(0.5);
  const from = immediate ? 90 : 70;
  const row = drawn.orders.find((row) => row.id === 'edit-stop')!;
  const entry = drawn.orders.find((row) => row.id === 'edit-entry')!;
  const pending = {
    side: entrySide,
    price: 100,
    nativeSize: rng.pick([0.25, 0.25, 0.5]),
    marketFilled: true,
    stop: rng.chance(0.5) ? null : at(80),
    ...(rng.chance(0.2) ? { filled: true as const } : {}),
  };
  const resting = {
    id: 'reserved',
    side: entrySide,
    price: at(85),
    nativeSize: rng.pick([0.25, 0.5]),
    marketFilled: false,
    stop: rng.chance(0.2) ? null : at(60),
    ...(rng.chance(0.1) ? { latestRest: at(80) } : {}),
    ...(rng.chance(0.1) ? { alternateTerms: true as const } : {}),
    ...(rng.chance(0.1) ? { bracketUnread: true as const } : {}),
  };
  return {
    side,
    mode: rng.pick(['snap', 'refuse']),
    edit: { orderId: 'edit-stop', fromPrice: at(from), toPrice: at(rng.pick([85, 95, 96, 97])), reduceOnly: true },
    book: {
      ...drawn,
      policy: {
        kind: 'enforced',
        maxLoss: { kind: 'amount', value: rng.pick([5, 10, 20, 50]) },
        bufferBps: rng.pick([0, 10]),
      },
      orders: [
        { ...row, price: at(from), amount: immediate ? 0 : 2, remaining: immediate ? 0 : 2, extra: undefined },
        ...(immediate
          ? [
              { ...row, id: 'immediate', price: at(101), amount: 0, remaining: 0, extra: undefined },
              { ...entry, price: at(95), amount: 0.25, remaining: 0.25, stopLoss: at(80) },
            ]
          : []),
      ],
      extraEntries: immediate ? [pending, ...(rng.chance(0.3) ? [{ ...pending, stop: at(70) }] : [])] : [resting],
      hooks: { nativeRemaining: {} },
    },
  };
};

/**
 * TEAL-493: a stop-limit whose limit is on the wrong side of its trigger, so it protects nothing, moved closer: across
 * its limit (a new stop, judged on the venue's listed worlds beside an entry it already left beyond) or still short of
 * it (no change), larger or at its size, beside a farther whole stop, a stopless entry past it and a bracketed one.
 */
const stopLimitCrossInput = (rng: Rng) => {
  const drawn = amendBook(rng);
  const side = drawn.positions[0].side;
  const at = (price: number) => (side === PositionSide.Long ? price : 200 - price);
  const stop = drawn.orders.find((row) => row.id === 'edit-stop')!;
  const entry = drawn.orders.find((row) => row.id === 'edit-entry')!;
  const trigger = rng.pick([90, 92, 94, 96]);
  const limit = trigger + rng.pick([0.5, 1, 2, 3]);
  const size = rng.pick([0, 0.25, 0.5]);
  const toPrice = rng.chance(0.25) ? limit - 0.5 : Math.min(99.5, limit + rng.pick([0.5, 1, 2, 4]));
  const toSize = size > 0 && rng.chance(0.25) ? rng.pick(['whole', 0.75]) : undefined;
  return {
    side,
    mode: rng.pick(['snap', 'refuse']),
    edit: {
      orderId: 'edit-stop',
      fromPrice: at(trigger),
      toPrice: at(toPrice === trigger ? limit + 0.5 : toPrice),
      ...(toSize === undefined ? {} : { fromNativeSize: size, toNativeSize: toSize }),
      reduceOnly: true,
    },
    book: {
      ...drawn,
      orders: [
        {
          ...stop,
          price: at(trigger),
          amount: size,
          remaining: size,
          extra: { conditionalOrderPrice: at(limit) },
        },
        { ...stop, id: 'far-stop', price: at(rng.pick([80, 85])), amount: 0, remaining: 0, extra: undefined },
        { ...entry, id: 'deep', price: at(75), amount: 0.5, remaining: 0.5, stopLoss: undefined },
        ...(rng.chance(0.7)
          ? [
              {
                ...entry,
                price: at(rng.pick([82, 88, 93])),
                amount: 0.25,
                remaining: 0.25,
                stopLoss: at(rng.pick([70, 78])),
              },
            ]
          : []),
      ],
      extraEntries: undefined,
      hooks: { nativeRemaining: {}, bracketStopOf: { deep: null } },
    },
  };
};

/** A stop made smaller beside a farther stop a flat may cancel with the position, and stopless entries past it (TEAL-1089). */
const stopSmallerInput = (rng: Rng) => {
  const drawn = amendBook(rng);
  const side = drawn.positions[0].side;
  const at = (price: number) => (side === PositionSide.Long ? price : 200 - price);
  const row = drawn.orders.find((order) => order.id === 'edit-stop')!;
  const entry = drawn.orders.find((order) => order.id === 'edit-entry')!;
  const from = rng.pick([75, 80, 85]);
  const whole = rng.chance(0.6);
  const size = whole ? 0 : 2;
  const scoped = () => {
    const stopScope = rng.pick([
      OrderStopScope.Position,
      OrderStopScope.Position,
      OrderStopScope.Standalone,
      undefined,
    ]);
    return stopScope === undefined ? {} : { stopScope };
  };
  return {
    side,
    mode: rng.pick(['snap', 'refuse']),
    edit: {
      orderId: 'edit-stop',
      fromPrice: at(from),
      toPrice: at(rng.pick([from, 80, 85, 90, 92])),
      fromNativeSize: whole ? 'whole' : size,
      toNativeSize: rng.pick([0.5, 1, 1.25, 1.5, 1.75]),
      reduceOnly: true,
    },
    book: {
      ...drawn,
      policy: {
        kind: 'enforced',
        maxLoss: { kind: 'amount', value: rng.pick([20, 50, 100, 400]) },
        bufferBps: rng.pick([0, 10]),
      },
      orders: [
        {
          ...row,
          price: at(from),
          amount: size,
          remaining: size,
          // on the wrong side of its trigger, the stop protects nothing until the edit crosses it
          extra: { ...scoped(), ...(rng.chance(0.5) ? { conditionalOrderPrice: at(from + rng.pick([-5, 1])) } : {}) },
        },
        { ...row, id: 'far', price: at(60), amount: 0, remaining: 0, extra: scoped() },
        { ...entry, id: 'bare-near', price: at(95), amount: 1, remaining: 1, stopLoss: undefined },
        ...(rng.chance(0.8)
          ? [
              {
                ...entry,
                id: 'bare-far',
                price: at(rng.pick([65, 70, 82])),
                amount: 0.5,
                remaining: 0.5,
                stopLoss: undefined,
              },
            ]
          : []),
      ],
      extraEntries: undefined,
      hooks: { nativeRemaining: {}, bracketStopOf: { 'bare-near': null, 'bare-far': null } },
    },
  };
};

/** Small books deliberately reaching the exact listing, ties, partial coverage and amend searches. */
const amendBook = (rng: Rng): BookSpec => {
  const drawn = genBook(rng);
  const side = rng.pick([PositionSide.Long, PositionSide.Short]);
  const entrySide = side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell;
  const exitSide = side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy;
  const at = (price: number) => (side === PositionSide.Long ? price : 200 - price);
  const row = (id: string, price: number, amount: number, stop: boolean) => ({
    id,
    symbol: 'SYM',
    status: OrderStatus.Open,
    type: stop ? OrderType.StopLoss : OrderType.Limit,
    side: stop ? exitSide : entrySide,
    price: at(price),
    amount,
    remaining: amount,
    filled: 0,
    reduceOnly: stop,
    lastUpdate: 0,
  });
  const stop = row('edit-stop', rng.pick([70, 85, 90, 95, 100, 105]), rng.pick([0, 0.5, 1, 2]), true);
  const entry = row('edit-entry', rng.pick([80, 85, 90, 95, 100, 105]), rng.pick([0.25, 0.5, 1, 2]), false);
  return {
    ...drawn,
    ctx: {
      market: {
        ...drawn.ctx.market,
        isInverse: false,
        isSpot: false,
        info: {},
        contractSize: 1,
        precision: { price: 0.5, amount: 0.25 },
        takerFee: rng.pick([0, 0.0006]),
      },
      balanceInQuote: true,
    },
    policy: {
      kind: 'enforced',
      maxLoss: { kind: 'amount', value: rng.pick([5, 10, 20, 50]) },
      bufferBps: rng.pick([0, 10]),
    },
    positions: [
      {
        symbol: 'SYM',
        side,
        contracts: 1,
        notional: 100,
        entryPrice: 100,
        positionMode: PositionMode.OneWay,
        extra: { contractsNative: 1 },
        unrealizedPnl: 0,
        realizedPnl: 0,
        leverage: 10,
        liquidationPrice: null,
        lastUpdate: 0,
      },
    ],
    positionsLoaded: true,
    referencePrice: 100,
    lotStep: 0.25,
    orders: [
      {
        ...stop,
        ...(rng.chance(0.25) ? { extra: { conditionalOrderPrice: at(rng.pick([60, 80, 90, 100, 110])) } } : {}),
      },
      { ...entry, ...(rng.chance(0.6) ? { stopLoss: at(rng.pick([60, 75, 80, 90])) } : {}) },
      ...(rng.chance(0.5) ? [row('far-stop', 60, 0, true)] : []),
    ],
    extraEntries: rng.chance(0.3)
      ? [
          {
            side: entrySide,
            price: at(95),
            nativeSize: 0.5,
            marketFilled: rng.chance(0.5),
            ...(rng.chance(0.5) ? { stop: at(70) } : {}),
          },
        ]
      : undefined,
    plannedStops: undefined,
    farthestBrackets: {},
    frozenMaxLoss: undefined,
    autoStopMaxAdverseMoveBps: undefined,
    hooks: {
      nativeRemaining: {},
      ...(rng.chance(0.15) ? { bracketStopOf: { 'edit-entry': null } } : {}),
      ...(rng.chance(0.15) ? { worstFillOf: { 'edit-entry': { price: at(105), marketFilled: false } } } : {}),
    },
  };
};

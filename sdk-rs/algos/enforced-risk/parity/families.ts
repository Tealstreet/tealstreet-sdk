import type { Rng } from './generate';
import type { Order } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskBook,
  EnforcedRiskWorkingEntry,
} from '../../../../packages/script-api-core/src/order/enforcedRisk';

import { OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  autoStopBook,
  autoStopOpening,
  autoStopPrice,
  beyondUnknownMessage,
  classifyExposure,
  decideEnforcedRisk,
  decideEntryStopAmend,
  enforceOpeningRisk,
  isWorkingOpeningOrder,
  maxLossStopPrice,
  readEnforcedRiskBudget,
  readEnforcedRiskVenueFloor,
  unknownBracketMessage,
} from '../../../../packages/script-api-core/src/order/enforcedRisk';
import { bookOut, buildBook, buildLegacyAutoStopBook, type BookSpec } from './book';
import { genBook, genCandidate, genLegs } from './generate';

/** One family: how to draw an input, and what the oracle answers for it. */
export interface Family {
  readonly cases: number;
  readonly input: (rng: Rng) => unknown;
  readonly run: (input: never) => unknown;
}

const sideOf = (rng: Rng) => (rng.chance(0.5) ? PositionSide.Long : PositionSide.Short);
const entrySideOf = (side: PositionSide) => (side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell);
const sceneOf = (book: BookSpec) => ({
  market: book.ctx.market,
  center: book.referencePrice ?? 100,
  tick: book.ctx.market.precision.price,
  lot: book.ctx.market.precision.amount,
});

/** A loaded, enforced book holding a position: where an add floor can cap (the first of a few draws that is one). */
const heldBook = (rng: Rng): BookSpec => {
  let book = genBook(rng);
  for (let tries = 0; tries < 20; tries += 1) {
    const held = book.positionsLoaded && book.policy.kind === 'enforced' && book.positions.some((p) => p.contracts > 0);
    if (held) return book;
    book = genBook(rng);
  }
  return book;
};

/** A held book reduced to its positions and their loss stops, so the add floor, not a refusal, decides the size. */
const plainHeldBook = (rng: Rng): BookSpec => {
  const book = heldBook(rng);
  const exits = (o: Order) =>
    o.type === OrderType.StopLoss && book.positions.some((p) => p.contracts > 0 && o.side !== entrySideOf(p.side));
  const orders = book.orders.filter(exits).map((o) => ({ ...o, status: OrderStatus.Open }));
  return {
    ...book,
    orders,
    extraEntries: undefined,
    hooks: { nativeRemaining: Object.fromEntries(orders.map((o) => [o.id, o.remaining])) },
  };
};

/** A side holding a position most of the time: the add floor binds only there. */
const heldSideOf = (rng: Rng, book: BookSpec) => {
  const held = book.positions.filter((p) => p.contracts > 0).map((p) => p.side);
  return held.length > 0 && rng.chance(0.85) ? rng.pick(held) : sideOf(rng);
};

/**
 * The policy's `minStopDistancePct`: absent (the 0.5% default), invalid (the default again), a configured percent, or
 * one landing on a whole number of ticks from the reference, or between two ticks.
 */
const withAddFloor = (rng: Rng, book: BookSpec): BookSpec => {
  if (book.policy.kind !== 'enforced' || rng.chance(0.2)) return book;
  const reference = book.referencePrice;
  const tick = book.ctx.market.precision.price;
  const ticks = rng.int(1, 400) + (rng.chance(0.5) ? 0 : rng.pick([0.25, 0.5, 0.75]));
  const minStopDistancePct =
    typeof reference === 'number' && reference > 0 && tick > 0 && rng.chance(0.45)
      ? (ticks * tick * 100) / reference
      : rng.chance(0.1)
        ? rng.pick([0, -1, 100, 150, NaN])
        : rng.pick([0.05, 0.1, 0.25, 0.5, 1, 2, 5, 10]);
  return { ...book, policy: { ...book.policy, minStopDistancePct } };
};

const autoStopOptions = (rng: Rng, book: BookSpec, side: PositionSide) => {
  const stops = book.orders.filter((o) => o.side !== entrySideOf(side) && o.type !== 'limit');
  const position = book.positions.find((p) => p.side === side);
  return {
    ...(stops.length > 0 && rng.chance(0.4) ? { stopOrderId: rng.pick(stops).id } : {}),
    ...(rng.chance(0.3) ? { stopOrderId: 'enforced-risk-auto-stop' } : {}),
    ...(rng.chance(0.3) && position?.liquidationPrice ? { liquidationPrice: position.liquidationPrice } : {}),
    ...(rng.chance(0.2) ? { liquidationBufferBps: rng.pick([0, 50, 200]) } : {}),
    ...(rng.chance(0.45) ? { ownership: ownershipOf(rng, book) } : {}),
  };
};

/** `ownsStop`/`ownsEntryBracket` as data (TEAL-645): owned stop ids, and the entries keeping the auto price. */
interface Ownership {
  readonly stops: readonly string[];
  readonly entryOrders: readonly string[];
  readonly entryIndexes: readonly number[];
}

const ownershipOf = (rng: Rng, book: BookSpec): Ownership => {
  const share = rng.pick([0, 0.5, 1]);
  return {
    stops: book.orders.filter(() => rng.chance(share)).map((o) => o.id),
    entryOrders: book.orders.filter(() => rng.chance(share)).map((o) => o.id),
    entryIndexes: (book.extraEntries ?? []).flatMap((_, i) => (rng.chance(share) ? [i] : [])),
  };
};

/** The options a host passes: the ownership tables as the predicates, an extra entry known by identity. */
const owned = <T extends { ownership?: Ownership }>(book: EnforcedRiskBook, options: T | undefined) => {
  if (options?.ownership === undefined) return options;
  const { ownership, ...rest } = options;
  const entries = book.extraEntries ?? [];
  return {
    ...rest,
    ownsStop: (order: Order) => ownership.stops.includes(order.id),
    ownsEntryBracket: (entry: Order | EnforcedRiskWorkingEntry) =>
      'status' in entry
        ? ownership.entryOrders.includes(entry.id)
        : ownership.entryIndexes.includes(entries.indexOf(entry)),
  };
};

/**
 * Order terms `genBook` never draws but hosts send: venue-proven position stops (`extra.stopScope`), whose sized set
 * `autoStopBook` completes with a remainder stop, stop-limits (`extra.conditionalOrderPrice`), which auto stop loss
 * cannot price, and a fine lot step, where `readEnforcedRiskBudget`'s billion-lot probe fits.
 */
const withHostTerms = (rng: Rng, book: BookSpec): BookSpec => {
  const allPosition = rng.chance(0.6);
  const orders = book.orders.map((o) => {
    const stop = o.type === 'stop_market' || o.type === 'trailing_stop_market';
    const scoped =
      stop && o.amount > 0 && o.close !== true && (allPosition || rng.chance(0.2))
        ? { stopScope: rng.chance(0.9) ? ('position' as const) : ('standalone' as const) }
        : {};
    const limited =
      o.type !== 'limit' && o.type !== 'market' && rng.chance(0.06) ? { conditionalOrderPrice: o.price } : {};
    return Object.keys(scoped).length + Object.keys(limited).length > 0
      ? ({ ...o, extra: { ...scoped, ...limited } } as Order)
      : o;
  });
  const fine = book.lotStep !== undefined && rng.chance(0.1);
  return {
    ...book,
    orders,
    ...(fine
      ? {
          lotStep: 1e-8,
          ctx: {
            ...book.ctx,
            market: { ...book.ctx.market, precision: { ...book.ctx.market.precision, amount: 1e-8 } },
          },
        }
      : {}),
  };
};

/** A book and a stop on it with the TS's own max-loss price for that stop (`null` when it prices none). */
const edgeDraw = (rng: Rng) => {
  const book = withHostTerms(rng, genBook(rng));
  const side = sideOf(rng);
  const stops = book.orders.filter((o) => o.side !== entrySideOf(side) && o.type !== 'limit');
  const stopOrderId = stops.length > 0 && rng.chance(0.85) ? rng.pick(stops).id : 'new-stop';
  const nativeSize = rng.chance(0.6) ? ('whole' as const) : rng.int(1, 30) * book.ctx.market.precision.amount;
  return {
    book,
    side,
    stopOrderId,
    nativeSize,
    found: maxLossStopPrice(buildBook(book), side, stopOrderId, nativeSize),
  };
};

export const CORE_FAMILIES: Record<string, Family> = {
  isWorkingOpeningOrder: {
    cases: 400,
    input: (rng) => {
      const book = genBook(rng);
      return {
        book,
        index: rng.int(0, Math.max(0, book.orders.length - 1)),
        side: rng.pick([OrderSide.Buy, OrderSide.Sell]),
      };
    },
    run: ({ book, index, side }: { book: BookSpec; index: number; side: OrderSide }) => {
      const built = buildBook(book);
      const order = built.orders[index];
      return order === undefined ? null : isWorkingOpeningOrder(order, side, built.legOf);
    },
  },
  classifyExposure: {
    cases: 800,
    input: (rng) => {
      const book = genBook(rng);
      return {
        book,
        candidate: genCandidate(rng, book),
        options: {
          ...(rng.chance(0.4) ? { pendingCloses: rng.pick([0, 1, 5, Infinity, NaN]) } : {}),
          ...(rng.chance(0.5) ? { reduceOnlyMarket: rng.chance(0.5) } : {}),
        },
      };
    },
    run: ({ book, candidate, options }: { book: BookSpec; candidate: never; options: never }) =>
      classifyExposure(candidate, book.positions, book.ctx.market, options),
  },
  decideEnforcedRisk: {
    cases: 2500,
    input: (rng) => {
      const book = genBook(rng);
      return { book, candidate: genCandidate(rng, book) };
    },
    run: ({ book, candidate }: { book: BookSpec; candidate: never }) => decideEnforcedRisk(buildBook(book), candidate),
  },
  enforceOpeningRisk: {
    cases: 2500,
    input: (rng) => {
      const book = genBook(rng);
      return { book, candidate: genCandidate(rng, book), mode: rng.pick(['cap', 'refuse']) };
    },
    run: ({ book, candidate, mode }: { book: BookSpec; candidate: never; mode: never }) =>
      enforceOpeningRisk(buildBook(book), candidate, mode),
  },
  readEnforcedRiskBudget: {
    cases: 1500,
    input: (rng) => {
      const book = withHostTerms(rng, genBook(rng));
      const side = sideOf(rng);
      const scene = sceneOf(book);
      const leg = rng.chance(0.5) ? genLegs(rng, scene, entrySideOf(side), scene.center)[0] : undefined;
      return {
        book,
        side,
        ...(leg
          ? {
              assumedFill: {
                price: leg.price,
                marketFilled: leg.marketFilled,
                ...(leg.trigger === undefined ? {} : { trigger: leg.trigger }),
              },
            }
          : {}),
        ...(rng.chance(0.3) ? { autoStop: autoStopOptions(rng, book, side) } : {}),
      };
    },
    run: ({
      book,
      side,
      assumedFill,
      autoStop,
    }: {
      book: BookSpec;
      side: PositionSide;
      assumedFill?: never;
      autoStop?: never;
    }) => {
      const built = buildLegacyAutoStopBook(book);
      return readEnforcedRiskBudget(built, side, assumedFill, owned(built, autoStop));
    },
  },
  readEnforcedRiskVenueFloor: {
    cases: 800,
    input: (rng) => ({ book: withHostTerms(rng, genBook(rng)), side: sideOf(rng) }),
    run: ({ book, side }: { book: BookSpec; side: PositionSide }) => readEnforcedRiskVenueFloor(buildBook(book), side),
  },
  maxLossStopPrice: {
    cases: 1200,
    input: (rng) => {
      const book = withHostTerms(rng, genBook(rng));
      const side = sideOf(rng);
      const stops = book.orders.filter((o) => o.side !== entrySideOf(side));
      return {
        book,
        side,
        stopOrderId: stops.length > 0 && rng.chance(0.7) ? rng.pick(stops).id : 'new-stop',
        ...(rng.chance(0.5)
          ? { nativeSize: rng.chance(0.5) ? 'whole' : rng.int(1, 30) * book.ctx.market.precision.amount }
          : {}),
      };
    },
    run: ({
      book,
      side,
      stopOrderId,
      nativeSize,
    }: {
      book: BookSpec;
      side: PositionSide;
      stopOrderId: string;
      nativeSize?: never;
    }) => maxLossStopPrice(buildBook(book), side, stopOrderId, nativeSize),
  },
  maxLossStopPriceEdge: {
    cases: 1200,
    input: (rng) => {
      // the stop search's rounding arms fire only at a tick-sized edge: an entry or a max loss placed right at the
      // price the TS finds for the same book, so the boundary sits on a tick
      // redraw until the TS prices a stop: most generated books price none
      let draw = edgeDraw(rng);
      for (let tries = 0; draw.found === null && tries < 40; tries++) draw = edgeDraw(rng);
      const { book, side, stopOrderId, nativeSize, found } = draw;
      if (found === null || book.policy.kind !== 'enforced') return { book, side, stopOrderId, nativeSize };
      const tick = book.ctx.market.precision.price;
      const away = side === PositionSide.Long ? -1 : 1;
      const at = found + rng.pick([-1, 0, 0, 1]) * tick * away;
      const size = book.ctx.market.precision.amount * rng.int(1, 20);
      const withEntry: BookSpec = {
        ...book,
        orders: [
          ...book.orders,
          {
            id: 'edge',
            status: OrderStatus.Open,
            symbol: book.ctx.market.symbol,
            type: OrderType.Limit,
            side: entrySideOf(side),
            price: at,
            amount: size,
            filled: 0,
            remaining: size,
            reduceOnly: false,
            lastUpdate: 0,
            ...(rng.chance(0.85) ? { stopLoss: at + tick * away } : {}),
          } as Order,
        ],
      };
      const scaled = (spec: BookSpec, by: number): BookSpec =>
        spec.policy.kind === 'enforced'
          ? {
              ...spec,
              policy: { ...spec.policy, maxLoss: { ...spec.policy.maxLoss, value: spec.policy.maxLoss.value * by } },
            }
          : spec;
      const base = rng.chance(0.9) ? withEntry : book;
      // the max loss whose stop crosses the entry's tick: bisect it with the TS itself, so the boundary sits there
      const past = (by: number) => {
        const price = maxLossStopPrice(buildBook(scaled(base, by)), side, stopOrderId, nativeSize);
        return price !== null && (price - at) * away >= 0;
      };
      let low = 0.25;
      let high = 4;
      if (!past(low) && past(high)) {
        for (let i = 0; i < 24; i++) {
          const mid = (low + high) / 2;
          if (past(mid)) high = mid;
          else low = mid;
        }
      }
      // just short of the crossing the boundary sits inside the entry's tick, where rounding lands on it
      const by = rng.pick([low, low, low, low * (1 - 1e-4), high, 1]);
      const edged = scaled(base, by * rng.pick([1, 1 - 1e-12, 1 + 1e-12, 1 - 1e-9, 1 + 1e-9]));
      return { book: edged, side, stopOrderId, nativeSize };
    },
    run: ({
      book,
      side,
      stopOrderId,
      nativeSize,
    }: {
      book: BookSpec;
      side: PositionSide;
      stopOrderId: string;
      nativeSize?: never;
    }) => maxLossStopPrice(buildBook(book), side, stopOrderId, nativeSize),
  },
  autoStopPrice: {
    cases: 1500,
    input: (rng) => {
      const book = withHostTerms(rng, genBook(rng));
      const side = sideOf(rng);
      const scene = sceneOf(book);
      return {
        book,
        side,
        options: {
          ...autoStopOptions(rng, book, side),
          ...(rng.chance(0.3) ? { candidateLegs: genLegs(rng, scene, entrySideOf(side), scene.center) } : {}),
          ...(rng.chance(0.15)
            ? {
                candidate: {
                  side: rng.pick([OrderSide.Buy, OrderSide.Sell]),
                  ...(rng.chance(0.3) ? { reduceOnly: true } : {}),
                },
              }
            : {}),
        },
      };
    },
    run: ({ book, side, options }: { book: BookSpec; side: PositionSide; options: never }) => {
      const built = buildLegacyAutoStopBook(book);
      return autoStopPrice(built, side, owned(built, options));
    },
  },
  autoStopBook: {
    cases: 800,
    input: (rng) => {
      const book = withHostTerms(rng, genBook(rng));
      const side = sideOf(rng);
      const scene = sceneOf(book);
      const sign = side === PositionSide.Long ? -1 : 1;
      return {
        book,
        side,
        price: Math.round((scene.center * (1 + (sign * rng.range(0.2, 8)) / 100)) / scene.tick) * scene.tick,
      };
    },
    run: ({ book, side, price }: { book: BookSpec; side: PositionSide; price: number }) =>
      bookOut(autoStopBook(buildBook(book), side, price)),
  },
  autoStopOpening: {
    cases: 1500,
    input: (rng) => {
      const book = withHostTerms(rng, genBook(rng));
      const side = sideOf(rng);
      const scene = sceneOf(book);
      return {
        book,
        side,
        legs: genLegs(rng, scene, entrySideOf(side), scene.center),
        options: {
          ...autoStopOptions(rng, book, side),
          ...(rng.chance(0.3)
            ? {
                candidate: {
                  side: rng.pick([OrderSide.Buy, OrderSide.Sell]),
                  ...(rng.chance(0.3) ? { reduceOnly: true } : {}),
                },
              }
            : {}),
        },
      };
    },
    run: ({ book, side, legs, options }: { book: BookSpec; side: PositionSide; legs: never; options: never }) => {
      const built = buildLegacyAutoStopBook(book);
      return autoStopOpening(built, side, legs, owned(built, options));
    },
  },
  // TEAL-828: the add floor in force, as the resident prices adds (TEAL-835), not the legacy tick bound
  autoStopPriceAtFloor: {
    cases: 1500,
    input: (rng) => {
      const book = withAddFloor(rng, withHostTerms(rng, genBook(rng)));
      const side = heldSideOf(rng, book);
      const scene = sceneOf(book);
      return {
        book,
        side,
        options: {
          ...autoStopOptions(rng, book, side),
          candidateLegs: genLegs(rng, scene, entrySideOf(side), scene.center),
        },
      };
    },
    run: ({ book, side, options }: { book: BookSpec; side: PositionSide; options: never }) => {
      const built = buildBook(book);
      return autoStopPrice(built, side, owned(built, options));
    },
  },
  autoStopOpeningAtFloor: {
    cases: 2000,
    input: (rng) => {
      const drawn = rng.chance(0.5) ? plainHeldBook(rng) : rng.chance(0.5) ? heldBook(rng) : genBook(rng);
      const book = withAddFloor(rng, withHostTerms(rng, drawn));
      const side = heldSideOf(rng, book);
      const scene = sceneOf(book);
      return {
        book,
        side,
        legs: genLegs(rng, scene, entrySideOf(side), scene.center),
        options: autoStopOptions(rng, book, side),
      };
    },
    run: ({ book, side, legs, options }: { book: BookSpec; side: PositionSide; legs: never; options: never }) => {
      const built = buildBook(book);
      return autoStopOpening(built, side, legs, owned(built, options));
    },
  },
  decideEntryStopAmend: {
    cases: 1500,
    input: (rng) => entryStopAmendInput(rng),
    run: ({ before, after, side, edit }: { before: BookSpec; after: BookSpec; side: PositionSide; edit: never }) =>
      decideEntryStopAmend(buildBook(before), buildBook(after), side, edit),
  },
  unknownBracketMessage: {
    cases: 200,
    input: (rng) => ({ entries: entriesOf(rng) }),
    run: ({ entries }: { entries: never }) => unknownBracketMessage(entries),
  },
  beyondUnknownMessage: {
    cases: 200,
    input: (rng) => ({ entries: entriesOf(rng) }),
    run: ({ entries }: { entries: never }) => beyondUnknownMessage(entries),
  },
};

const entriesOf = (rng: Rng) =>
  rng.chance(0.15)
    ? undefined
    : Array.from({ length: rng.int(0, 4) }, (_, i) => ({
        ...(rng.chance(0.7) ? { orderId: `o${i}` } : {}),
        side: rng.pick([OrderSide.Buy, OrderSide.Sell]),
        price: rng.pick([100.5, 0.1 + 0.2, 30_000, 1e-7]),
        nativeSize: rng.pick([1, 0.001, 0.1 + 0.2, 1234.5678]),
        ...(rng.chance(0.2) ? { filled: true as const } : {}),
        ...(rng.chance(0.2) ? { addStopAt: 99.5 } : {}),
        ...(rng.chance(0.2) ? { pending: true as const } : {}),
        ...(rng.chance(0.2) ? { cancelling: true as const } : {}),
      }));

/**
 * An amend of a resting entry's stop as hosts send it (`enforcedRisk.test.ts`): the book read without the amend
 * (`before`) and the book with it reserved (`after`: an amend layer carrying the new bracket, the row's own bracket
 * hook moved, or the same book, as advice probes ask), the new stop sometimes folded into the record first.
 */
const entryStopAmendInput = (rng: Rng) => {
  const drawn = genBook(rng);
  const side = sideOf(rng);
  const scene = sceneOf(drawn);
  const entrySide = entrySideOf(side);
  const sign = side === PositionSide.Long ? -1 : 1;
  const stopPast = (price: number) =>
    Math.max(scene.tick, Math.round((price * (1 + (sign * rng.range(0.3, 4)) / 100)) / scene.tick) * scene.tick);
  // a roomier max loss, so a move farther is judged within it rather than refused as already over
  const roomy =
    drawn.policy.kind === 'enforced' && rng.chance(0.7)
      ? {
          policy: {
            ...drawn.policy,
            maxLoss: { kind: 'percentOfAdjustedBalance' as const, value: rng.pick([20, 50, 100]) },
          },
        }
      : {};
  // most amends act on a book whose entries each carry a readable bracket, where the gate prices rather than refuses
  const before: BookSpec = rng.chance(0.5)
    ? {
        ...drawn,
        ...roomy,
        orders: [
          ...drawn.orders.map((o) =>
            o.side === entrySide && !o.reduceOnly && o.stopLoss === undefined
              ? { ...o, stopLoss: stopPast(o.price) }
              : o,
          ),
          ...drawn.positions
            .filter((p) => p.side === side)
            .map((p) => ({
              id: 'whole-stop',
              status: OrderStatus.Open,
              symbol: p.symbol,
              type: OrderType.StopLoss,
              side: side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy,
              price: stopPast(p.entryPrice),
              amount: 0,
              filled: 0,
              remaining: 0,
              reduceOnly: true,
              lastUpdate: 0,
            })),
        ],
        ...(drawn.extraEntries && {
          extraEntries: drawn.extraEntries.map(({ bracketUnread: _unread, ...entry }) =>
            entry.side === entrySide && typeof entry.stop !== 'number'
              ? { ...entry, stop: stopPast(entry.price) }
              : entry,
          ),
        }),
      }
    : { ...drawn, ...roomy };
  const rows = before.orders.filter((o) => o.side === entrySide && !o.reduceOnly);
  const extras = (before.extraEntries ?? [])
    .map((entry, index) => ({ entry, index }))
    .filter(({ entry }) => entry.side === entrySide);
  const row = rows.length > 0 && (extras.length === 0 || rng.chance(0.75)) ? rng.pick(rows) : undefined;
  const extra = row === undefined && extras.length > 0 ? rng.pick(extras) : undefined;
  const at = row?.price ?? extra?.entry.price ?? scene.center;
  const priceOff = (pct: number) =>
    Math.max(scene.tick, Math.round((at * (1 + (sign * pct) / 100)) / scene.tick) * scene.tick);
  const oldStop = row ? (row.stopLoss ?? before.hooks.bracketStopOf?.[row.id] ?? undefined) : extra?.entry.stop;
  const fromStop =
    oldStop != null && rng.chance(0.7) ? oldStop : rng.chance(0.15) ? priceOff(rng.range(0.5, 8)) : undefined;
  const toStop = rng.chance(0.15) ? null : rng.chance(0.03) ? rng.pick([NaN, 0, -1]) : priceOff(rng.range(-0.5, 10));
  const reservation = extra && before.hooks.reservationOf?.find((r) => r.index === extra.index);
  const orderId = rng.chance(0.05)
    ? 'missing'
    : row
      ? rng.chance(0.8)
        ? row.id
        : undefined
      : (extra?.entry.id ?? reservation?.orderId);
  const replacement =
    row && rng.chance(0.45)
      ? {
          entryStopReplacementOf: {
            ...before.hooks.entryStopReplacementOf,
            [row.id]: rng.chance(0.75)
              ? { scope: 'order' as const, replacesPrevious: true }
              : { scope: rng.pick(['order', 'position', 'unknown'] as const), replacesPrevious: rng.chance(0.5) },
          },
        }
      : {};
  const read: BookSpec = { ...before, hooks: { ...before.hooks, ...replacement } };
  let after: BookSpec = read;
  const mode = rng.pick(['layer', 'layer', 'hook', 'same']);
  if (mode === 'layer' && row) {
    const layer = {
      side: entrySide,
      price: row.price,
      nativeSize: read.hooks.nativeRemaining[row.id] ?? row.remaining,
      marketFilled: false,
      stop: toStop,
      ...(toStop !== null && rng.chance(0.3) ? { knownStops: [toStop] } : {}),
    };
    const extraEntries = [...(read.extraEntries ?? []), layer];
    const reservationOf = [
      ...(read.hooks.reservationOf ?? []),
      { index: extraEntries.length - 1, sendId: 'amend', orderId: row.id },
    ];
    after = { ...read, extraEntries, hooks: { ...read.hooks, reservationOf } };
  } else if (mode === 'hook' && row) {
    after = { ...read, hooks: { ...read.hooks, bracketStopOf: { ...read.hooks.bracketStopOf, [row.id]: toStop } } };
  } else if (mode !== 'same' && extra) {
    // the reserved entry's own bracket moved, as a reservation's amend does
    const extraEntries = (read.extraEntries ?? []).map((entry, i) =>
      i === extra.index ? { ...entry, stop: toStop } : entry,
    );
    after = { ...read, extraEntries };
  }
  if (toStop !== null && Number.isFinite(toStop) && toStop > 0 && rng.chance(0.4)) {
    const key = side === PositionSide.Long ? 'long' : 'short';
    const record = after.farthestBrackets[key];
    const folded =
      record === undefined ? toStop : side === PositionSide.Long ? Math.min(record, toStop) : Math.max(record, toStop);
    after = { ...after, farthestBrackets: { ...after.farthestBrackets, [key]: folded } };
  }
  return {
    before: read,
    after,
    side,
    edit: {
      ...(fromStop === undefined ? {} : { fromStop }),
      toStop,
      ...(orderId === undefined ? {} : { orderId }),
    },
  };
};

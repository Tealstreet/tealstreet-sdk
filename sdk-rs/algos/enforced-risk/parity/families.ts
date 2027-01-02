import type { Rng } from './generate';
import type { Order } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskBook,
  EnforcedRiskWorkingEntry,
} from '../../../../packages/script-api-core/src/order/enforcedRisk';

import { OrderSide, OrderStatus, OrderStopScope, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  autoStopAddFloor,
  autoStopBook,
  autoStopOpening,
  autoStopPrice,
  beyondUnknownMessage,
  classifyExposure,
  decideEnforcedRisk,
  decideEntryStopAmend,
  decideStopEdit,
  enforceOpeningRisk,
  isWorkingOpeningOrder,
  maxLossStopPrice,
  readEnforcedRiskBudget,
  readEnforcedRiskVenueFloor,
  unknownBracketMessage,
} from '../../../../packages/script-api-core/src/order/enforcedRisk';
import {
  enforcedRiskBook,
  limitEntry,
  LINEAR_BTCUSDT,
  openPosition,
  stopOrder,
} from '../../../../packages/script-api-core/src/order/enforcedRisk.fixtures';
import {
  DEFAULT_MIN_STOP_DISTANCE_PCT,
  isValidMinStopDistancePct,
} from '../../../../packages/script-api-core/src/order/enforcedRiskSettings';
import { bookOut, buildBook, buildLegacyAutoStopBook, type BookSpec } from './book';
import { genBook, genCandidate, genLegs, genScene, withOwnStopMark } from './generate';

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
 * answers `stopLimit` for where a market stop would fit, and a fine lot step, where `readEnforcedRiskBudget`'s
 * billion-lot probe fits.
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

/** The default, configured floors, and invalid ones the policy reads as the default. */
const FLOOR_PERCENTS = [undefined, undefined, 0.5, 0.25, 0.75, 1, 1.5, 2, 3.3, 0.1, 5, 74.5, 0, -1, 75, 80, 100, NaN];

/** The fewest ticks a reference can be for `percent` of it to be a whole number of ticks. */
const ticksPerWholeFloor = (percent: number) => {
  let ticks = 1;
  while (Math.abs(((ticks * percent) / 100) % 1) > 1e-9 && ticks < 10_000) ticks += 1;
  return ticks;
};

/**
 * An add with Auto SL's minimum stop distance live (TEAL-828): an enforced policy, a position on the side and the
 * default or a configured floor. `grid` sets the reference so the floor lands exactly on a tick, between ticks, or
 * where `genBook` drew it. Most adds rest near the market, so the floor rather than the deepest entry is the
 * nearest stop. TEAL-828's short-side case is reference 2.2, tick 0.001 and a 0.5% floor, whose stop is 2.211.
 * `edge` forces the two floors TEAL-828 moved to the TypeScript's answer: past a learned venue band, and past the
 * liquidation buffer for a one-lot add that fits its max loss there.
 */
const floorDraw = (rng: Rng, edge?: 'band' | 'liquidation') => {
  const issueCase = edge === undefined && rng.chance(0.08);
  const side = issueCase ? PositionSide.Short : sideOf(rng);
  const percent = issueCase ? rng.pick([undefined, 0.5]) : rng.pick(FLOOR_PERCENTS);
  const effective = isValidMinStopDistancePct(percent) ? percent : DEFAULT_MIN_STOP_DISTANCE_PCT;
  const grid = issueCase ? 'exact' : rng.pick(['exact', 'exact', 'between', 'drawn'] as const);
  const drawn = genScene(rng);
  const tick = issueCase ? 0.001 : drawn.tick;
  const step = ticksPerWholeFloor(effective);
  const ticks = issueCase ? 2200 : Math.max(1, Math.round(drawn.center / (step * tick))) * step;
  const reference = (grid === 'between' ? ticks + 1 : ticks) * tick;
  const market = { ...drawn.market, precision: { ...drawn.market.precision, price: tick } };
  const scene = { ...drawn, market, tick, center: reference };
  const entrySide = entrySideOf(side);
  // mostly a position already under a whole stop, where an add is priced rather than refused for its missing stop
  const stopped = rng.chance(0.8);
  const usable = (spec: BookSpec) =>
    spec.policy.kind === 'enforced' &&
    spec.positions.some((p) => p.side === side) &&
    (!stopped ||
      spec.orders.some(
        (o) => o.side !== entrySide && o.type === OrderType.StopLoss && o.amount === 0 && o.status === OrderStatus.Open,
      ));
  let book = genBook(rng, scene);
  while (!usable(book)) book = genBook(rng, scene);
  book = withHostTerms(rng, book);
  const resting = rng.chance(0.4);
  const policy = { ...book.policy, ...(percent !== undefined && { minStopDistancePct: percent }) };
  const loss = side === PositionSide.Long ? -1 : 1;
  const legs = genLegs(rng, scene, entrySide, reference)
    .map((leg) =>
      resting || rng.chance(0.3)
        ? leg
        : {
            ...leg,
            price: Math.max(tick, Math.round((reference * (1 + (loss * rng.range(-0.2, 0.1)) / 100)) / tick) * tick),
          },
    )
    .map((leg) => (edge === 'liquidation' ? { ...leg, nativeSize: book.lotStep ?? scene.lot } : leg));
  // a learned band at a fraction of the floor's distance, and a liquidation inside the floor
  const learnedBps = Math.max(1, Math.floor(effective * 100 * rng.range(0.2, 0.8)));
  const liquidationPrice = Math.round((reference * (1 + (loss * effective * rng.range(0.3, 0.9)) / 100)) / tick) * tick;
  const extraEntries = resting ? book.extraEntries : book.extraEntries?.filter((entry) => entry.side !== entrySide);
  const input = {
    grid,
    ...(edge && { edge }),
    side,
    book: {
      ...book,
      policy,
      ...(grid !== 'drawn' && { referencePrice: reference }),
      ...(edge === 'band' && {
        autoStopMaxAdverseMoveBps: { [side === PositionSide.Long ? 'long' : 'short']: learnedBps },
      }),
      orders: resting ? book.orders : book.orders.filter((o) => !isWorkingOpeningOrder(o, entrySide)),
      extraEntries: extraEntries?.length ? extraEntries : undefined,
    },
    legs,
    options: {
      ...autoStopOptions(rng, book, side),
      ...(rng.chance(0.2) ? { candidate: { side: rng.pick([OrderSide.Buy, OrderSide.Sell]) } } : {}),
      ...(edge === 'liquidation' && { liquidationPrice }),
    },
  };
  return input;
};

/**
 * An add the floor caps without lowering the whole lots it admits: a book where the floor caps one large leg to
 * `k` lots, asked for `k` lots and a fraction. Without the floor it still admits `k` whole lots, so the cap
 * carries no `minStopDistancePct`. The oracle sizes it; past 200 draws the last draw goes as it is.
 */
const keepsWholeLotsDraw = (rng: Rng) => {
  let input = floorDraw(rng);
  for (let tries = 0; tries < 200; tries += 1, input = floorDraw(rng)) {
    const lot = input.book.lotStep;
    if (lot === undefined || input.legs.length === 0) continue;
    const built = buildBook(input.book);
    const leg = { ...input.legs[0], nativeSize: lot * 1e6 };
    const probe = autoStopOpening(built, input.side, [leg], owned(built, input.options as never));
    if (probe.kind !== 'price' || probe.minStopDistancePct === undefined) continue;
    return { ...input, edge: 'keepsWholeLots', legs: [{ ...leg, nativeSize: probe.sentSize + lot * 0.9 }] };
  }
  return input;
};

const floorInput = (rng: Rng) => {
  if (!rng.chance(0.18)) return floorDraw(rng);
  const edge = rng.pick(['band', 'liquidation', 'keepsWholeLots'] as const);
  return edge === 'keepsWholeLots' ? keepsWholeLotsDraw(rng) : floorDraw(rng, edge);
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

/**
 * A flat short with two entries whose stops cannot be read, one filling past the whole stop: cancelling that one alone
 * does not admit the opening and adding its stop does, the one repair `openingBlockerAdvice` offers. `genBook` almost
 * never draws it, and `autoStopLoss` must word that refusal without changing its decision (TEAL-615).
 */
const entryStopRepairDraw = (rng: Rng): BookSpec => {
  const book = genBook(rng);
  const { center, tick, lot } = sceneOf(book);
  const at = (percent: number) => Math.round((center * (1 + percent / 100)) / tick) * tick;
  const entry = (id: string, price: number) => ({
    ...limitEntry(PositionSide.Short, price, lot * rng.int(1, 9), { id }),
    symbol: book.ctx.market.symbol,
  });
  return {
    ...book,
    policy: { kind: 'enforced', maxLoss: { kind: 'amount', value: 1e9 }, bufferBps: 0 },
    positions: [],
    positionsLoaded: true,
    referencePrice: center,
    orders: [
      entry('read', at(-0.2)),
      entry('bare', at(0.8)),
      { ...stopOrder(PositionSide.Short, at(2.3), 0, { id: 'stop' }), symbol: book.ctx.market.symbol },
    ],
    farthestBrackets: { short: at(4) },
    plannedStops: undefined,
    extraEntries: undefined,
    hooks: {
      nativeRemaining: {},
      worstFillOf: { bare: { price: at(10), marketFilled: false } },
      entryStopReplacementOf: { bare: { scope: 'order', replacesPrevious: true } },
    },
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
      return { book, candidate: withOwnStopMark(genCandidate(rng, book), book) };
    },
    run: ({ book, candidate }: { book: BookSpec; candidate: never }) => decideEnforcedRisk(buildBook(book), candidate),
  },
  enforceOpeningRisk: {
    cases: 3100,
    input: (rng) => {
      if (rng.chance(0.2)) return restingBesideStopsInput(rng);
      if (rng.chance(0.04)) {
        const book = entryStopRepairDraw(rng);
        const { center, lot } = sceneOf(book);
        const legs = [{ price: center, nativeSize: lot * rng.int(1, 50), marketFilled: true }];
        return { book, candidate: { side: OrderSide.Sell, legs }, mode: rng.pick(['cap', 'refuse']) };
      }
      const book = genBook(rng);
      return { book, candidate: withOwnStopMark(genCandidate(rng, book), book), mode: rng.pick(['cap', 'refuse']) };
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
      const drawn = withHostTerms(rng, genBook(rng));
      const side = sideOf(rng);
      const scene = sceneOf(drawn);
      const sign = side === PositionSide.Long ? -1 : 1;
      // the attached stop of an entry only its reservation shows (TEAL-693)
      const reserved = drawn.extraEntries?.find((e) => e.id !== undefined && e.side === entrySideOf(side));
      const leg = reserved && {
        ...stopOrder(side, Math.max(scene.tick, reserved.price * (1 + sign * 0.1)), reserved.nativeSize, {
          id: `${reserved.id}__stop_loss`,
          parentId: reserved.id,
          reduceOnly: false,
        }),
        symbol: drawn.ctx.market.symbol,
      };
      const book: BookSpec = leg
        ? {
            ...drawn,
            orders: [...drawn.orders, leg],
            hooks: {
              ...drawn.hooks,
              nativeRemaining: { ...drawn.hooks.nativeRemaining, [leg.id]: leg.remaining },
            },
          }
        : drawn;
      return {
        book,
        side,
        price: Math.round((scene.center * (1 + (sign * rng.range(0.2, 8)) / 100)) / scene.tick) * scene.tick,
        options: autoStopOptions(rng, book, side),
      };
    },
    run: ({ book, side, price, options }: { book: BookSpec; side: PositionSide; price: number; options: never }) => {
      const built = buildBook(book);
      return bookOut(autoStopBook(built, side, price, owned(built, options)));
    },
  },
  autoStopOpening: {
    cases: 1500,
    input: (rng) => {
      // TEAL-736: ordinary random books rarely reach a stuck bracket plus an oversized add.
      // Scale the reviewer's book and vary ownership, partial fills and leg count in the default corpus.
      if (rng.chance(0.25)) {
        const scale = rng.pick([0.5, 1, 2]);
        const side = PositionSide.Long;
        const trader = rng.chance(0.5);
        const partly = rng.pick(['e1', 'e2']);
        const terms = rng.pick([
          'inline',
          'inline',
          'childOnly',
          'childElsewhere',
          'childUnreadable',
          'unread',
          'repeated',
          'distinct',
          'reserved',
        ] as const);
        const child = terms.startsWith('child');
        const entries = [
          limitEntry(side, 44_200, 0.5 * scale, { id: 'e1', stopLoss: 43_463.1 }),
          limitEntry(side, 44_000, 0.538 * scale, { id: 'e2', stopLoss: 43_463.1 }),
        ];
        const partial = rng.chance(0.7);
        const orders = [
          stopOrder(side, 43_463.1, 0, {
            id: 'whole',
            close: true,
            ...(rng.chance(0.2) && { extra: { conditionalOrderPrice: 43_400 } }),
          }),
          ...entries
            .filter((order) => terms !== 'reserved' || order.id !== 'e2')
            .map((order) => (terms === 'childOnly' && order.id === partly ? { ...order, stopLoss: undefined } : order))
            .map((order) => (!trader && partial && order.id === partly ? { ...order, filled: 0.1 * scale } : order)),
          ...entries
            .filter((order) => child && order.id === partly)
            .map((order) =>
              stopOrder(
                side,
                terms === 'childOnly' ? 43_463.1 : terms === 'childElsewhere' ? 43_300 : NaN,
                order.amount,
                { id: `${order.id}__stop_loss`, parentId: order.id, reduceOnly: false },
              ),
            ),
        ];
        const extraEntries =
          terms === 'reserved'
            ? [
                {
                  side: OrderSide.Buy,
                  price: 44_000,
                  nativeSize: 0.538 * scale,
                  marketFilled: false,
                  id: 'e2',
                  ...rng.pick([
                    { stop: 43_463.1, knownStops: [43_463.1] },
                    { stop: 43_463.1, knownStops: [43_463.1, 43_400] },
                    { bracketUnread: true as const },
                    {},
                  ]),
                },
              ]
            : undefined;
        const { nativeRemaining: remaining, ...data } = enforcedRiskBook({
          positions: [openPosition(side, 0.919 * scale, 44_512)],
          orders,
          referencePrice: 44_535,
          maxLoss: { kind: 'amount', value: 1_729.2 * scale },
          farthestBrackets: { long: 43_463.1 },
          ...(extraEntries && { extraEntries }),
        });
        const book: BookSpec = {
          ...data,
          lotStep: 0.001 * scale,
          hooks: {
            nativeRemaining: Object.fromEntries(orders.map((order) => [order.id, remaining(order)])),
            ...(terms === 'unread' && { bracketUnreadOf: { [partly]: true } }),
            ...(terms === 'repeated' && { knownStopsOf: { [partly]: [43_463.1, 43_463.1] } }),
            ...(terms === 'distinct' && { knownStopsOf: { [partly]: [43_463.1, 43_463.2] } }),
            ...(terms === 'reserved' && { reservationOf: [{ index: 0, sendId: 'send0', orderId: 'e2' }] }),
          },
        };
        const count = rng.pick([1, 2, 3]);
        const size = rng.pick([0.136, 1.7, 5]) * scale * rng.range(1, 1.2);
        return {
          book,
          side,
          legs: Array.from({ length: count }, () => ({ price: 44_535, nativeSize: size / count, marketFilled: true })),
          options: {
            stopOrderId: 'whole',
            ...(trader ? { ownership: { stops: ['whole'], entryOrders: [], entryIndexes: [] } } : {}),
          },
        };
      }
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
  // the floor the search starts from and every field of the result, cap attribution and its absence included
  autoStopOpeningFloor: {
    cases: 800,
    input: floorInput,
    run: ({ book, side, legs, options }: { book: BookSpec; side: PositionSide; legs: never; options: never }) => {
      const built = buildBook(book);
      return {
        floor: autoStopAddFloor(built, side) ?? null,
        opening: autoStopOpening(built, side, legs, owned(built, options)),
      };
    },
  },
  autoStopPriceFloor: {
    cases: 300,
    input: floorInput,
    run: ({ book, side, legs, options }: { book: BookSpec; side: PositionSide; legs: never; options: never }) => {
      const built = buildBook(book);
      return autoStopPrice(built, side, { ...owned(built, options), candidateLegs: legs });
    },
  },
  decideEntryStopAmend: {
    cases: 1500,
    input: (rng) => entryStopAmendInput(rng),
    run: ({ before, after, side, edit }: { before: BookSpec; after: BookSpec; side: PositionSide; edit: never }) =>
      decideEntryStopAmend(buildBook(before), buildBook(after), side, edit),
  },
  partialBesideFull: {
    cases: 800,
    input: (rng) => partialBesideFullInput(rng),
    run: ({ book, side, candidate, edit }: { book: BookSpec; side: PositionSide; candidate: never; edit: never }) => {
      const built = buildBook(book);
      return {
        opening: enforceOpeningRisk(built, candidate, 'cap'),
        budget: readEnforcedRiskBudget(built, side),
        edit: decideStopEdit(built, side, edit, 'refuse'),
      };
    },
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

/**
 * Bybit's books where a Partial bracket may work beside a later Full one (TEAL-559), which `genBook` does not reach: one
 * whole stop, up to two sized ones, and resting entries that mostly carry their own attached stop.
 */
const partialBesideFullInput = (rng: Rng) => {
  const side = sideOf(rng);
  const at = (price: number) => (side === PositionSide.Long ? price : 200 - price);
  const market = { ...LINEAR_BTCUSDT, takerFee: rng.pick([0, 0.0005]), precision: { amount: 0.5, price: 0.01 } };
  const position = { extra: { stopScope: OrderStopScope.Position } };
  const full = rng.int(80, 94);
  const entries = Array.from({ length: rng.int(1, 3) }, (_, i) => {
    const price = rng.int(84, 99);
    const stop = rng.chance(0.85) ? { stopLoss: at(rng.int(72, price - 1) + 0.25) } : {};
    return limitEntry(side, at(price), rng.int(1, 2), { id: `entry${i}`, ...stop });
  });
  const orders = [
    stopOrder(side, at(full), 0, { id: 'full', ...position }),
    ...Array.from({ length: rng.pick([0, 0, 1, 2]) }, (_, i) =>
      stopOrder(side, at(rng.int(80, 96) + 0.5), rng.int(1, 3), {
        id: `sized${i}`,
        ...(rng.chance(0.5) ? position : {}),
      }),
    ),
    ...entries,
  ];
  const { nativeRemaining: remaining, ...data } = enforcedRiskBook({
    market,
    bufferBps: rng.pick([0, 5]),
    referencePrice: 100,
    maxLoss: { kind: 'amount', value: rng.int(20, 160) },
    positions: rng.chance(0.8) ? [openPosition(side, rng.int(1, 2), 100, market)] : [],
    orders,
    farthestBrackets: side === PositionSide.Long ? { long: at(72) } : { short: at(72) },
  });
  const book: BookSpec = {
    ...data,
    hooks: {
      nativeRemaining: Object.fromEntries(orders.map((order) => [order.id, remaining(order)])),
      bracketStopOf: Object.fromEntries(
        entries.filter((entry) => entry.stopLoss === undefined).map((entry) => [entry.id, null]),
      ),
    },
  };
  return {
    book,
    side,
    candidate: {
      side: entrySideOf(side),
      legs: [{ price: 100, nativeSize: rng.int(1, 4), marketFilled: true }],
      attachedStop: at(rng.int(80, 98)),
    },
    edit: { orderId: 'full', fromPrice: at(full), toPrice: at(rng.int(76, 97)), reduceOnly: true },
  };
};

/**
 * A limit with its own stop that adds to a position closed by a whole stop, sized stops left beside it, which `genBook`
 * seldom draws: the strict count prices every lot at the farthest stop, and the venue's listed worlds decide.
 */
const restingBesideStopsInput = (rng: Rng) => {
  const side = sideOf(rng);
  const at = (price: number) => (side === PositionSide.Long ? price : 200 - price);
  const market = { ...LINEAR_BTCUSDT, takerFee: rng.pick([0, 0.0005]), precision: { amount: 0.5, price: 0.01 } };
  const position = { extra: { stopScope: OrderStopScope.Position } };
  const held = rng.int(1, 2);
  const orders = [
    ...(rng.chance(0.85)
      ? [stopOrder(side, at(rng.int(75, 94)), 0, { id: 'whole', ...(rng.chance(0.5) ? position : {}) })]
      : []),
    ...Array.from({ length: rng.int(1, 2) }, (_, i) =>
      stopOrder(side, at(rng.int(60, 96) + 0.5), rng.chance(0.6) ? held : rng.pick([0.5, 1, 3]), { id: `sized${i}` }),
    ),
    ...Array.from({ length: rng.pick([0, 0, 1]) }, (_, i) => {
      const price = rng.int(80, 98);
      return limitEntry(side, at(price), 1, { id: `entry${i}`, stopLoss: at(rng.int(70, price - 1) + 0.25) });
    }),
  ];
  const { nativeRemaining: remaining, ...data } = enforcedRiskBook({
    market,
    bufferBps: rng.pick([0, 5]),
    referencePrice: 100,
    // an unread max loss admits nothing
    maxLoss: { kind: 'amount', value: rng.chance(0.04) ? NaN : rng.int(20, 100) },
    positions: [openPosition(side, held, 100, market)],
    orders,
    farthestBrackets: side === PositionSide.Long ? { long: at(60) } : { short: at(60) },
  });
  const price = rng.int(80, 98) + 0.75;
  // a second leg, a leg past the market or a stop on the wrong side of it is no listed world
  const legs = [
    { price: at(rng.chance(0.05) ? 101 : price), nativeSize: rng.pick([0.5, 1, 2, 4]), marketFilled: false },
    ...(rng.chance(0.2) ? [{ price: at(price - 1), nativeSize: 1, marketFilled: false }] : []),
  ];
  const book: BookSpec = {
    ...data,
    hooks: { nativeRemaining: Object.fromEntries(orders.map((order) => [order.id, remaining(order)])) },
  };
  return {
    book,
    candidate: {
      side: entrySideOf(side),
      legs,
      attachedStop: at(rng.int(70, 97)),
      ...(rng.chance(0.5) ? { ownStop: true } : {}),
    },
    mode: rng.pick(['cap', 'refuse']),
  };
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
 * An amend of a resting entry's stop as hosts send it (`enforcedRisk.openingSends.test.ts`): the book read without
 * the amend (`before`) and the book with it reserved (`after`: an amend layer carrying the new bracket, the row's own
 * bracket hook moved, or the same book, as advice probes ask), the new stop sometimes folded into the record first.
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

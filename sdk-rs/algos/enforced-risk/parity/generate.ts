import type { Market, Order, Position } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskCandidate,
  EnforcedRiskLeg,
  EnforcedRiskWorkingEntry,
} from '../../../../packages/script-api-core/src/order/enforcedRisk';
import type { EnforcedRiskAccountPolicy } from '../../../../packages/script-api-core/src/order/enforcedRiskSettings';
import type { BookSpec } from './book';

import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';

/** mulberry32: small, seedable, and identical on every Node. */
export const rngOf = (seed: number) => {
  let a = seed >>> 0;
  const next = () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const rng = {
    next,
    /** True with probability `p`. */
    chance: (p: number) => next() < p,
    int: (lo: number, hi: number) => lo + Math.floor(next() * (hi - lo + 1)),
    pick: <T>(items: readonly T[]): T => items[Math.floor(next() * items.length)],
    /** A uniform value in [lo, hi). */
    range: (lo: number, hi: number) => lo + next() * (hi - lo),
  };
  return rng;
};
export type Rng = ReturnType<typeof rngOf>;

const snap = (value: number, step: number) => Math.round(value / step) * step;

export interface Scene {
  readonly market: Market;
  readonly center: number;
  readonly tick: number;
  readonly lot: number;
}

export const genScene = (rng: Rng): Scene => {
  const flavour = rng.pick(['linear', 'linear', 'linear', 'inverse', 'quanto', 'contract']);
  const tick = rng.pick([0.1, 0.5, 0.01, 1, 0.0001]);
  const center = snap(rng.pick([100, 2500, 30_000, 1.2345, 65_432.1]) * rng.range(0.8, 1.2), tick);
  const lot = flavour === 'inverse' || flavour === 'quanto' ? rng.pick([1, 10]) : rng.pick([0.001, 0.01, 1, 0.1]);
  const market = {
    reduceOnlyMarket: rng.chance(0.5),
    id: 'SYM',
    symbol: 'SYM',
    base: 'BASE',
    quote: rng.pick(['USDT', 'USD', 'USDC']),
    active: true,
    precision: { amount: lot, price: tick },
    limits: { amount: { min: lot, max: 1e7 }, leverage: { min: 1, max: 100 } },
    contractSize: flavour === 'contract' ? rng.pick([0.01, 10, 0.1]) : 1,
    isInverse: flavour === 'inverse',
    ...(rng.chance(0.85) ? { takerFee: rng.pick([0.0005, 0.0006, 0.0002, 0, 0.001]) } : {}),
    ...(rng.chance(0.03) ? { takerFee: rng.pick([NaN, -0.001]) } : {}),
    ...(flavour === 'quanto' ? { info: { isQuanto: true } } : {}),
    ...(rng.chance(0.03) ? { isSpot: true } : {}),
  } as Market;
  return { market, center, tick, lot };
};

const lossSign = (side: PositionSide) => (side === PositionSide.Long ? -1 : 1);
const exitSide = (side: PositionSide) => (side === PositionSide.Long ? OrderSide.Sell : OrderSide.Buy);
const entrySide = (side: PositionSide) => (side === PositionSide.Long ? OrderSide.Buy : OrderSide.Sell);

/** A price `pct` percent from `from` in the loss (sign -1/1) direction, on the tick. */
const priceAt = (scene: Scene, from: number, pct: number, sign: number) =>
  Math.max(scene.tick, snap(from * (1 + (sign * pct) / 100), scene.tick));

const lots = (rng: Rng, scene: Scene, max = 40) => rng.int(1, max) * scene.lot;

let seq = 0;
const order = (scene: Scene, fields: Partial<Order>): Order => {
  const amount = fields.amount ?? 0;
  const filled = fields.filled ?? 0;
  return {
    id: `o${++seq}`,
    status: OrderStatus.Open,
    symbol: scene.market.symbol,
    type: OrderType.Limit,
    side: OrderSide.Buy,
    price: scene.center,
    amount,
    filled,
    remaining: Math.max(0, amount - filled),
    reduceOnly: false,
    lastUpdate: 0,
    ...fields,
  } as Order;
};

const STATUSES = [
  OrderStatus.Open,
  OrderStatus.Open,
  OrderStatus.Open,
  OrderStatus.Open,
  OrderStatus.Creating,
  OrderStatus.Updating,
  OrderStatus.Canceling,
  OrderStatus.Closed,
];

const genPosition = (rng: Rng, scene: Scene, side: PositionSide, mode: PositionMode): Position => {
  const entryPrice = priceAt(scene, scene.center, rng.range(0, 3), rng.chance(0.5) ? 1 : -1);
  const nativeSize = lots(rng, scene, 60);
  const contractSize = scene.market.contractSize ?? 1;
  const base = nativeSize * contractSize;
  const position = {
    id: `SYM:${side}`,
    symbol: scene.market.symbol,
    side,
    entryPrice,
    contracts: scene.market.isInverse ? base / entryPrice : base,
    notional: scene.market.isInverse ? base : base * entryPrice,
    leverage: 10,
    positionMode: mode,
    unrealizedPnl: 0,
    realizedPnl: 0,
    liquidationPrice: rng.chance(0.4) ? priceAt(scene, entryPrice, rng.range(2, 30), lossSign(side)) : null,
    lastUpdate: 0,
    ...(rng.chance(0.85) ? { extra: { contractsNative: nativeSize } } : {}),
  } as Position;
  if (rng.chance(0.03)) return { ...position, contracts: position.contracts * 1.5 } as Position;
  return position;
};

/** Orders around a side's trade: stops, take profits, resting entries, closers and attached legs. */
const genOrders = (rng: Rng, scene: Scene, side: PositionSide, anchor: number): Order[] => {
  const out: Order[] = [];
  const count = rng.int(0, 5);
  for (let i = 0; i < count; i += 1) {
    const status = rng.pick(STATUSES);
    const kind = rng.pick(['stop', 'stop', 'stop', 'trailing', 'tp', 'entry', 'entry', 'entry', 'trigger', 'closer']);
    if (kind === 'stop' || kind === 'trailing') {
      const amount = rng.chance(0.45) ? 0 : lots(rng, scene);
      out.push(
        order(scene, {
          type: kind === 'stop' ? OrderType.StopLoss : OrderType.TrailingStopLoss,
          side: exitSide(side),
          price: priceAt(scene, anchor, rng.range(-0.5, 8), lossSign(side)),
          amount,
          filled: amount > 0 && rng.chance(0.1) ? scene.lot : 0,
          reduceOnly: rng.chance(0.9),
          ...(rng.chance(0.1) ? { close: true } : {}),
          status,
        }),
      );
    } else if (kind === 'tp') {
      const amount = rng.chance(0.4) ? 0 : lots(rng, scene);
      out.push(
        order(scene, {
          type: OrderType.TakeProfit,
          side: exitSide(side),
          price: priceAt(scene, anchor, rng.range(0.5, 8), -lossSign(side)),
          amount,
          reduceOnly: rng.chance(0.85),
          status,
        }),
      );
    } else if (kind === 'entry' || kind === 'trigger') {
      const amount = lots(rng, scene);
      const entry = order(scene, {
        type: kind === 'entry' ? OrderType.Limit : rng.pick([OrderType.Conditional, OrderType.StopLoss]),
        side: entrySide(side),
        price: priceAt(scene, anchor, rng.range(-0.5, 6), lossSign(side)),
        amount,
        filled: rng.chance(0.15) ? Math.min(amount, scene.lot) : 0,
        status,
        ...(rng.chance(0.4) ? { stopLoss: priceAt(scene, anchor, rng.range(1, 12), lossSign(side)) } : {}),
        ...(rng.chance(0.2) ? { takeProfit: priceAt(scene, anchor, rng.range(1, 12), -lossSign(side)) } : {}),
      });
      const leg = entry.stopLoss !== undefined && rng.chance(0.4);
      // some venues report the attached stop only as its own row
      const childOnly = leg && rng.chance(0.4);
      out.push(childOnly ? { ...entry, stopLoss: undefined } : entry);
      if (leg) {
        const drift = rng.chance(0.25);
        // Bybit clones the entry; BloFin and Bitrue mark the leg reduce-only, KuCoin and Bitunix name no parent, Phemex
        // lists it at size 0 (TEAL-1404)
        const shape = rng.pick(['bybit', 'bybit', 'blofin', 'kucoin', 'bitunix', 'phemex']);
        const named = shape !== 'kucoin' && shape !== 'bitunix';
        out.push(
          order(scene, {
            id: `${entry.id}__${shape === 'bitunix' ? 'sl' : 'stop_loss'}`,
            ...(named ? { parentId: entry.id } : {}),
            type: rng.chance(0.08) ? OrderType.TakeProfit : OrderType.StopLoss,
            side: exitSide(side),
            price: rng.chance(0.08)
              ? rng.pick([0, NaN])
              : drift
                ? priceAt(scene, anchor, rng.range(1, 12), lossSign(side))
                : entry.stopLoss,
            amount: shape === 'phemex' ? 0 : amount,
            reduceOnly: shape !== 'bybit' && shape !== 'phemex',
            status: rng.chance(0.15) ? rng.pick(STATUSES) : OrderStatus.Open,
            ...(rng.chance(0.05) ? { symbol: 'OTHER' } : {}),
          }),
        );
      }
    } else {
      out.push(
        order(scene, {
          type: rng.pick([OrderType.Limit, OrderType.Market]),
          side: exitSide(side),
          price: priceAt(scene, anchor, rng.range(0, 4), -lossSign(side)),
          amount: lots(rng, scene),
          reduceOnly: rng.chance(0.7),
          status,
        }),
      );
    }
  }
  return out;
};

export const genEntry = (rng: Rng, scene: Scene): EnforcedRiskWorkingEntry => {
  const side = rng.chance(0.5) ? OrderSide.Buy : OrderSide.Sell;
  const positionSide = side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short;
  const price = priceAt(scene, scene.center, rng.range(-1, 5), lossSign(positionSide));
  const stop = () => priceAt(scene, price, rng.range(0.5, 10), lossSign(positionSide));
  return {
    side,
    price,
    nativeSize: lots(rng, scene),
    marketFilled: rng.chance(0.4),
    ...(rng.chance(0.2) ? { trigger: price } : {}),
    ...(rng.chance(0.3) ? { id: `algo${rng.int(1, 3)}` } : {}),
    ...(rng.chance(0.5) ? { stop: rng.chance(0.2) ? null : stop() } : {}),
    ...(rng.chance(0.2) ? { knownStops: [stop(), stop()] } : {}),
    ...(rng.chance(0.1) ? { bracketUnread: true as const } : {}),
    ...(rng.chance(0.1) ? { closeOnly: true as const } : {}),
    ...(rng.chance(0.15) ? { filled: true as const } : {}),
    ...(rng.chance(0.1) ? { worstFill: { price: stop(), marketFilled: rng.chance(0.5) } } : {}),
    ...(rng.chance(0.08) ? { latestRest: rng.chance(0.3) ? Infinity : stop() } : {}),
    ...(rng.chance(0.08) ? { alternateTerms: true as const } : {}),
  };
};

export const genPolicy = (rng: Rng): EnforcedRiskAccountPolicy => {
  if (rng.chance(0.05)) return { kind: 'off' };
  if (rng.chance(0.04)) return { kind: 'exempt' };
  return {
    kind: 'enforced',
    maxLoss: rng.chance(0.55)
      ? { kind: 'percentOfAdjustedBalance', value: rng.pick([0.5, 1, 2, 5, 0.1]) }
      : { kind: 'amount', value: rng.pick([10, 50, 100, 500, 2000]) },
    // the setting accepts 0 to 1,000 bps (MAX_ENFORCED_RISK_BUFFER_BPS), fractions included
    bufferBps: rng.chance(0.03) ? rng.pick([NaN, -5]) : rng.pick([0, 5, 10, 50, 0.5, 1, 25, 100, 333, 999, 1000]),
  };
};

/** A venue's minimum near one row's own value, so some stops fall under it. Drawn from the rows, so no other draw moves. */
const partialMinimum = (scene: Scene, orders: readonly Order[]): Pick<BookSpec, 'partialStopMinimum'> => {
  const row = orders.find((order) => order.reduceOnly && order.remaining > 0) ?? orders[0];
  if (!row || orders.length % 3 === 0) return {};
  const { market, center } = scene;
  const value = row.remaining * (market.contractSize ?? 1) * (market.isInverse ? 1 : center);
  return { partialStopMinimum: { long: value * 1.2, short: value * 0.9 } };
};

export const genBook = (rng: Rng, scene: Scene = genScene(rng)): BookSpec => {
  seq = 0;
  const hedged = rng.chance(0.3);
  const mode = hedged ? PositionMode.Hedged : PositionMode.OneWay;
  const sides = hedged
    ? [PositionSide.Long, PositionSide.Short].filter(() => rng.chance(0.6))
    : rng.chance(0.65)
      ? [rng.pick([PositionSide.Long, PositionSide.Short])]
      : [];
  const positions = sides.map((side) => genPosition(rng, scene, side, mode));
  const orderSides = sides.length > 0 ? sides : [rng.pick([PositionSide.Long, PositionSide.Short])];
  const orders = orderSides.flatMap((side) =>
    genOrders(rng, scene, side, positions.find((p) => p.side === side)?.entryPrice ?? scene.center),
  );
  if (rng.chance(0.15))
    orders.push(...genOrders(rng, scene, rng.pick([PositionSide.Long, PositionSide.Short]), scene.center));
  const extraEntries = Array.from({ length: rng.chance(0.4) ? rng.int(1, 3) : 0 }, () => genEntry(rng, scene));
  const ids = orders.map((o) => o.id);
  const stopFor = (side: PositionSide) => priceAt(scene, scene.center, rng.range(1, 10), lossSign(side));
  const table = <T>(p: number, value: () => T): Record<string, T> | undefined =>
    rng.chance(p) ? Object.fromEntries(ids.filter(() => rng.chance(0.5)).map((id) => [id, value()])) : undefined;
  const bracketStopOf = rng.chance(0.25)
    ? table(1, () => (rng.chance(0.25) ? null : stopFor(rng.pick([PositionSide.Long, PositionSide.Short]))))
    : undefined;
  // repeated evidence of the entry's own bracket, which the exact walk accepts, beside distinct alternatives
  const knownStopsFor = (o: Order) => {
    const bracket = bracketStopOf && Object.hasOwn(bracketStopOf, o.id) ? bracketStopOf[o.id] : o.stopLoss;
    return typeof bracket === 'number' && rng.chance(0.6)
      ? rng.pick([[bracket], [bracket, bracket]])
      : [stopFor(PositionSide.Long), stopFor(PositionSide.Short)];
  };
  const hooks = {
    nativeRemaining: Object.fromEntries(
      orders.map((o) => [o.id, rng.chance(0.05) ? 0 : rng.chance(0.1) ? o.remaining + scene.lot : o.remaining]),
    ),
    ...(bracketStopOf && { bracketStopOf }),
    ...(rng.chance(0.2) && {
      knownStopsOf: Object.fromEntries(orders.filter(() => rng.chance(0.6)).map((o) => [o.id, knownStopsFor(o)])),
    }),
    ...(rng.chance(0.15) && { bracketUnreadOf: table(1, () => rng.chance(0.5)) }),
    ...(hedged && rng.chance(0.5) && { legOf: table(1, () => rng.pick([PositionSide.Long, PositionSide.Short])) }),
    ...(rng.chance(0.1) && {
      worstFillOf: table(1, () => ({
        price: stopFor(rng.pick([PositionSide.Long, PositionSide.Short])),
        marketFilled: rng.chance(0.5),
      })),
    }),
    ...(rng.chance(0.1) && {
      entryStopReplacementOf: table(1, () => ({
        scope: rng.pick(['order', 'position', 'unknown'] as const),
        replacesPrevious: rng.chance(0.5),
      })),
    }),
    ...(extraEntries.length > 0 &&
      rng.chance(0.4) && {
        reservationOf: extraEntries
          .map((_, index) => ({
            index,
            sendId: `send${index}`,
            ...(rng.chance(0.5) ? { orderId: rng.pick(ids.length ? ids : ['none']) } : {}),
          }))
          .filter(() => rng.chance(0.7)),
      }),
  };
  const sideRecord = <T>(p: number, value: (side: PositionSide) => T) =>
    rng.chance(p)
      ? {
          ...(rng.chance(0.6) ? { long: value(PositionSide.Long) } : {}),
          ...(rng.chance(0.6) ? { short: value(PositionSide.Short) } : {}),
        }
      : undefined;
  const plannedStops = sideRecord(0.35, stopFor);
  const balanceInQuote = scene.market.isInverse ? rng.chance(0.2) : !rng.chance(0.03);
  const spec: BookSpec = {
    ctx: {
      market: scene.market,
      balanceInQuote,
      ...(scene.market.info?.isQuanto || rng.chance(0.1) ? { btcPrice: rng.pick([60_000, 0]) } : {}),
    },
    policy: genPolicy(rng),
    adjustedBalance: rng.chance(0.03)
      ? rng.pick([0, NaN])
      : rng.pick([1_000, 10_000, 50_000, 250]) * (scene.market.isInverse ? 1 / scene.center : 1),
    positions,
    positionsLoaded: !rng.chance(0.04),
    orders,
    referencePrice: rng.chance(0.03)
      ? undefined
      : priceAt(scene, scene.center, rng.range(0, 1), rng.chance(0.5) ? 1 : -1),
    lotStep: rng.chance(0.04) ? undefined : scene.lot,
    ...(plannedStops ? { plannedStops } : {}),
    farthestBrackets: sideRecord(0.4, stopFor) ?? {},
    reduceOnlyMarket: rng.chance(0.6),
    attachedStopOnResting: rng.chance(0.5),
    ...(rng.chance(0.15) ? { entryStopRefused: { resting: rng.chance(0.7), market: rng.chance(0.7) } } : {}),
    ...(extraEntries.length > 0 ? { extraEntries } : {}),
    ...(rng.chance(0.2) ? { frozenMaxLoss: sideRecord(1, () => rng.pick([5, 50, 200, -1])) } : {}),
    ...(rng.chance(0.15) ? { autoStopMaxAdverseMoveBps: sideRecord(1, () => rng.pick([100, 500, 2000, 0])) } : {}),
    ...(rng.chance(0.4) ? { autoStopLoss: true } : {}),
    ...partialMinimum(scene, orders),
    hooks: hooks as BookSpec['hooks'],
  };
  return rng.chance(0.45) ? tidy(rng, scene, spec) : spec;
};

export const genLegs = (rng: Rng, scene: Scene, side: OrderSide, reference: number): EnforcedRiskLeg[] => {
  const positionSide = side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short;
  return Array.from({ length: rng.chance(0.75) ? 1 : rng.int(2, 4) }, () => {
    const market = rng.chance(0.5);
    const price = market
      ? priceAt(scene, reference, rng.range(0, 0.3), -lossSign(positionSide))
      : priceAt(scene, reference, rng.range(-0.3, 4), lossSign(positionSide));
    return {
      price,
      nativeSize: rng.chance(0.03) ? rng.pick([0, NaN]) : lots(rng, scene, 80),
      marketFilled: market,
      ...(rng.chance(0.12)
        ? // some ahead of the market, past a plan or stop on its wrong side (TEAL-1281)
          { trigger: rng.chance(0.4) ? priceAt(scene, reference, rng.range(1, 6), -lossSign(positionSide)) : price }
        : {}),
    };
  });
};

export const genCandidate = (rng: Rng, book: BookSpec): EnforcedRiskCandidate => {
  const scene: Scene = {
    market: book.ctx.market,
    center: book.referencePrice ?? 100,
    tick: book.ctx.market.precision.price,
    lot: book.ctx.market.precision.amount,
  };
  const side = rng.chance(0.5) ? OrderSide.Buy : OrderSide.Sell;
  const positionSide = side === OrderSide.Buy ? PositionSide.Long : PositionSide.Short;
  return {
    side,
    legs: genLegs(rng, scene, side, scene.center),
    ...(rng.chance(0.12) ? { reduceOnly: true } : {}),
    ...(rng.chance(0.06) ? { closesPosition: true } : {}),
    ...(book.positions.some((p) => p.positionMode === PositionMode.Hedged) && rng.chance(0.7)
      ? { positionSide: rng.chance(0.8) ? positionSide : rng.pick([PositionSide.Long, PositionSide.Short]) }
      : {}),
    ...(rng.chance(0.3)
      ? {
          // some at the market or on its wrong side (TEAL-1281)
          attachedStop: priceAt(
            scene,
            scene.center,
            rng.chance(0.15) ? rng.range(-3, 0) : rng.range(0.5, 10),
            lossSign(positionSide),
          ),
        }
      : {}),
  };
};

/**
 * The candidate, half the time marked as carrying the trader's own stop: only where auto stop loss takes no part. Read
 * off the size, not drawn, so no case after it moves.
 */
export const withOwnStopMark = (candidate: EnforcedRiskCandidate, book: BookSpec): EnforcedRiskCandidate => {
  const lots = Math.round(candidate.legs[0].nativeSize / book.ctx.market.precision.amount);
  return candidate.attachedStop !== undefined && lots % 2 === 0 ? { ...candidate, ownStop: true } : candidate;
};

/**
 * A well-kept book: an enforced policy with readable costs, loaded positions each carrying a whole stop, working
 * rows, and none of the unread or alternate terms. Most real books look like this, and it is where the gate fits,
 * caps and walks its exact worlds rather than refusing.
 */
const tidy = (rng: Rng, scene: Scene, spec: BookSpec): BookSpec => {
  let policy = genPolicy(rng);
  while (policy.kind !== 'enforced' || !Number.isFinite(policy.bufferBps) || policy.bufferBps < 0)
    policy = genPolicy(rng);
  const market = { ...spec.ctx.market, takerFee: rng.pick([0.0005, 0.0006, 0.0002]), isSpot: undefined } as Market;
  const orders = spec.orders.map((o) => ({ ...o, status: OrderStatus.Open }));
  for (const position of spec.positions) {
    const hasWhole = orders.some(
      (o) => o.side === exitSide(position.side) && o.type === OrderType.StopLoss && o.amount === 0,
    );
    if (!hasWhole && rng.chance(0.85)) {
      orders.push(
        order(scene, {
          type: OrderType.StopLoss,
          side: exitSide(position.side),
          price: priceAt(scene, position.entryPrice, rng.range(0.5, 4), lossSign(position.side)),
          amount: 0,
          reduceOnly: true,
        }),
      );
    }
  }
  const planned = (side: PositionSide) =>
    priceAt(scene, scene.center, rng.chance(0.15) ? rng.range(-3, 0) : rng.range(0.5, 4), lossSign(side));
  const plannedStops =
    spec.positions.length === 0 && rng.chance(0.8)
      ? { long: planned(PositionSide.Long), short: planned(PositionSide.Short) }
      : spec.plannedStops;
  const extraEntries = (spec.extraEntries ?? [])
    .slice(0, 1)
    .map(({ bracketUnread: _u, alternateTerms: _a, worstFill: _w, latestRest: _l, ...entry }) => entry);
  const { nativeRemaining, ...rest } = spec.hooks;
  return {
    ...spec,
    ctx: { ...spec.ctx, market, ...(market.info?.isQuanto ? { btcPrice: 60_000 } : {}) },
    policy,
    adjustedBalance: rng.pick([1_000, 10_000, 50_000]) * (market.isInverse ? 1 / scene.center : 1),
    positionsLoaded: true,
    orders,
    referencePrice: spec.referencePrice ?? scene.center,
    lotStep: scene.lot,
    ...(plannedStops ? { plannedStops } : {}),
    ...(extraEntries.length > 0 ? { extraEntries } : { extraEntries: undefined }),
    hooks: {
      nativeRemaining: Object.fromEntries(orders.map((o) => [o.id, nativeRemaining[o.id] ?? o.remaining])),
      ...(rng.chance(0.3) ? rest : {}),
      reservationOf: undefined,
    },
  };
};

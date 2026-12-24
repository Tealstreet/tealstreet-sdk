import type { Family } from './families';
import type { Rng } from './generate';
import type {
  EnforcedRiskReservations,
  NewReservation,
  ReservationAck,
  ReservationAmend,
  ReservationBaseline,
  ReservationFillEvent,
  ReservationLeg,
  ReservationLegPositions,
  ReservationVenueRead,
} from '../../../../packages/script-api-core/src/order/enforcedRiskReservations';

import { OrderSide, OrderStatus, OrderType, PositionMode } from '@tealstreet/safe-cex/src/types';
import {
  absorbFills,
  acknowledgeSend,
  applyVenueRead,
  clearReservation,
  EnforcedRiskReservationError,
  NO_RESERVATIONS,
  openFillJournal,
  recordFill,
  releaseNotSent,
  reserveAmend,
  reserveRestingEntries,
  reserveSend,
  restingSendId,
  withReservations,
} from '../../../../packages/script-api-core/src/order/enforcedRiskReservations';
import { bookOut, buildBook, type BookSpec } from './book';
import { genBook } from './generate';

/**
 * The reservation ledger's families. A sequence starts from `NO_RESERVATIONS` and applies host-shaped operations,
 * recording the state (or the refusal) after each, so a divergence names the operation that caused it. The book
 * families read a generated book through a ledger an op sequence built.
 */

export type Op =
  | { readonly op: 'reserveSend'; readonly send: NewReservation }
  | { readonly op: 'openFillJournal'; readonly baseline: ReservationBaseline }
  | { readonly op: 'acknowledgeSend'; readonly id: string; readonly ack: ReservationAck }
  | { readonly op: 'releaseNotSent'; readonly id: string }
  | { readonly op: 'clearReservation'; readonly sendId: string; readonly at: number }
  | { readonly op: 'reserveAmend'; readonly amend: ReservationAmend }
  | {
      readonly op: 'recordFill';
      readonly event: ReservationFillEvent;
      readonly positionBefore: number | null;
    }
  | {
      readonly op: 'absorbFills';
      readonly account: string;
      readonly symbol: string;
      readonly positions: ReservationLegPositions;
    }
  | {
      readonly op: 'applyVenueRead';
      readonly account: string;
      readonly symbol: string;
      readonly read: ReservationVenueRead;
    };

const apply = (state: EnforcedRiskReservations, op: Op): EnforcedRiskReservations => {
  switch (op.op) {
    case 'reserveSend':
      return reserveSend(state, op.send);
    case 'openFillJournal':
      return openFillJournal(state, op.baseline);
    case 'acknowledgeSend':
      return acknowledgeSend(state, op.id, op.ack);
    case 'releaseNotSent':
      return releaseNotSent(state, op.id);
    case 'clearReservation':
      return clearReservation(state, op.sendId, op.at);
    case 'reserveAmend':
      return reserveAmend(state, op.amend);
    case 'recordFill':
      return recordFill(state, op.event, op.positionBefore);
    case 'absorbFills':
      return absorbFills(state, op.account, op.symbol, op.positions);
    case 'applyVenueRead':
      return applyVenueRead(state, op.account, op.symbol, op.read);
  }
};

type Step = { readonly state: EnforcedRiskReservations } | { readonly error: { code: string; message: string } };

/** A refusal leaves the ledger as it was: the host does not send what the ledger would not write. */
const step = (state: EnforcedRiskReservations, op: Op): Step => {
  try {
    return { state: apply(state, op) };
  } catch (error) {
    if (error instanceof EnforcedRiskReservationError) return { error: { code: error.code, message: error.message } };
    throw error;
  }
};

const replay = (ops: readonly Op[], from: EnforcedRiskReservations = NO_RESERVATIONS) => {
  let state = from;
  const out: unknown[] = [];
  for (const op of ops) {
    const next = step(state, op);
    if ('state' in next) state = next.state;
    out.push('state' in next ? next.state : { $error: next.error.message, code: next.error.code });
  }
  return { state, out };
};

/** What one sequence is about: a trade, a mode, its ids, and the venue's truth the host reads positions from. */
interface Universe {
  readonly account: string;
  readonly symbol: string;
  readonly hedged: boolean;
  readonly center: number;
  readonly tick: number;
  readonly lot: number;
  /** Resting rows the host can see: their venue id, client id and side. */
  readonly rows: readonly { readonly id: string; readonly clientOrderId?: string; readonly side: OrderSide }[];
  /** Chase or TWAP algo ids an extra entry carries. */
  readonly algoIds: readonly string[];
}

interface World {
  clock: number;
  seq: number;
  /** The positions that have landed at the venue, per leg; `pending` fills have not reached the store yet. */
  long: number;
  short: number;
  net: number;
  pending: { leg: ReservationLeg; signed: number }[];
  /** A run of attached-stop edits (TEAL-479/541): unread brackets, stacked stop amends, exact confirmations. */
  stops: boolean;
}

const legOfSide = (hedged: boolean, side: OrderSide): ReservationLeg =>
  !hedged ? 'net' : side === OrderSide.Buy ? 'long' : 'short';
const otherSide = (side: OrderSide) => (side === OrderSide.Buy ? OrderSide.Sell : OrderSide.Buy);
const signedMove = (leg: ReservationLeg, side: OrderSide, size: number) =>
  (leg === 'short') === (side === OrderSide.Sell) ? size : -size;

const land = (world: World, leg: ReservationLeg, signed: number) => {
  world[leg] += signed;
  if (leg === 'net') {
    world.long = Math.max(0, world.net);
    world.short = Math.max(0, -world.net);
  } else world.net = world.long - world.short;
};

/** The store's legs as hosts read them (`legPositions`): long and short, net their difference, null if unreadable. */
const positionsOf = (rng: Rng, world: World): ReservationLegPositions => {
  if (rng.chance(0.08)) return { long: null, short: null, net: null };
  const long = rng.chance(0.04) ? null : world.long;
  const short = rng.chance(0.04) ? null : world.short;
  return { long, short, net: long === null || short === null ? null : long - short };
};

const tick = (rng: Rng, world: World) => {
  world.clock += rng.int(0, 3);
  return world.clock;
};

const priceNear = (rng: Rng, u: Universe, pct: number) =>
  Math.max(u.tick, Math.round((u.center * (1 + rng.range(-pct, pct) / 100)) / u.tick) * u.tick);
const lotsOf = (rng: Rng, u: Universe, max = 30) => rng.int(1, max) * u.lot;
/** A stop on the loss side of `price` for an entry on `side`. */
const stopFor = (rng: Rng, u: Universe, side: OrderSide, price: number) =>
  Math.max(
    u.tick,
    Math.round((price * (1 + ((side === OrderSide.Buy ? -1 : 1) * rng.range(0.5, 8)) / 100)) / u.tick) * u.tick,
  );

const tradeOf = (rng: Rng, u: Universe) => ({
  account: rng.chance(0.9) ? u.account : 'other',
  symbol: rng.chance(0.9) ? u.symbol : 'ALT',
});

const pickId = (rng: Rng, state: EnforcedRiskReservations, world: World): string => {
  const sends = state.sends;
  const amends = sends.flatMap((r) => (r.pendingAmends ?? []).map((a) => a.amendId));
  const late = sends.flatMap((r) => (r.lateConfirmable ? [r.lateConfirmable.amendId] : []));
  const roll = rng.next();
  if (late.length > 0 && roll < (world.stops ? 0.4 : 0.2)) return rng.pick(late);
  if (world.stops && amends.length > 0 && roll < 0.6) return amends[amends.length - 1];
  if (amends.length > 0 && roll < (world.stops ? 0.8 : 0.55)) return rng.pick(amends);
  if (sends.length > 0 && roll < 0.95) return rng.pick(sends).sendId;
  return `gone${rng.int(1, world.seq + 1)}`;
};

const genSend = (rng: Rng, u: Universe, state: EnforcedRiskReservations, world: World): NewReservation => {
  const taken = [
    ...state.sends.map((r) => r.sendId),
    ...state.sends.flatMap((r) => (r.pendingAmends ?? []).map((a) => a.amendId)),
  ];
  const sendId = taken.length > 0 && rng.chance(0.05) ? rng.pick(taken) : `s${++world.seq}`;
  const row = u.rows.length > 0 && rng.chance(0.35) ? rng.pick(u.rows) : undefined;
  const side = row?.side ?? (rng.chance(0.5) ? OrderSide.Buy : OrderSide.Sell);
  // one-way reduce-only parts and close paths reserve as `closeOnly` (`EnforcedRiskSend.reserve`)
  const closeOnly = rng.chance(0.12) && (!u.hedged || rng.chance(0.2));
  const leg = u.hedged
    ? rng.chance(0.08) && !closeOnly
      ? legOfSide(true, otherSide(side))
      : legOfSide(true, closeOnly ? otherSide(side) : side)
    : 'net';
  const marketFilled = rng.chance(0.4);
  const price = priceNear(rng, u, 2);
  const algo = u.algoIds.length > 0 && rng.chance(0.25) ? rng.pick(u.algoIds) : undefined;
  const clientIds = [
    ...(row?.clientOrderId !== undefined && rng.chance(0.6)
      ? [row.clientOrderId]
      : rng.chance(0.7)
        ? [`c${world.seq}`]
        : []),
    ...(algo ? [algo] : []),
  ];
  const venueOrderIds = row && rng.chance(0.5) ? [row.id] : undefined;
  const bracket = world.stops ? rng.range(0.3, 1) : rng.next();
  return {
    sendId,
    price,
    nativeSize: closeOnly && rng.chance(0.3) ? rng.pick([0, NaN]) : lotsOf(rng, u),
    marketFilled,
    ...(rng.chance(0.15) ? { trigger: priceNear(rng, u, 2) } : {}),
    clientIds,
    ...(venueOrderIds ? { venueOrderIds } : {}),
    account: rng.chance(0.92) ? u.account : 'other',
    symbol: rng.chance(0.92) ? u.symbol : 'ALT',
    side,
    leg,
    ...(bracket < 0.5 ? { bracketStop: stopFor(rng, u, side, price) } : bracket < 0.65 ? { bracketStop: null } : {}),
    ...(rng.chance(0.1) ? { knownBrackets: [stopFor(rng, u, side, price), stopFor(rng, u, side, price)] } : {}),
    ...(rng.chance(0.05) ? { bracketUnread: true as const } : {}),
    ...(closeOnly ? { closeOnly: true as const } : {}),
  };
};

const genAck = (rng: Rng, state: EnforcedRiskReservations, world: World, id: string): ReservationAck => {
  const holder =
    state.sends.find((r) => r.pendingAmends?.some((a) => a.amendId === id)) ??
    state.sends.find((r) => r.sendId === id) ??
    state.sends.find((r) => r.lateConfirmable?.amendId === id);
  const amend = holder?.pendingAmends?.find((a) => a.amendId === id);
  const at = tick(rng, world);
  // an answer carries the venue id; a timeout carries none and is read only past its receive window
  const timedOut = rng.chance(world.stops ? 0.1 : 0.25);
  const accepted = timedOut
    ? undefined
    : rng.chance(world.stops ? 0.85 : 0.7)
      ? true
      : rng.chance(0.5)
        ? false
        : undefined;
  const stop =
    amend?.bracketStop ??
    holder?.lateConfirmable?.stop ??
    (holder?.bracketStop === null ? undefined : holder?.bracketStop);
  const confirm = accepted === true && stop !== undefined && stop !== null && rng.chance(world.stops ? 0.85 : 0.6);
  const exact = world.stops ? 0.95 : 0.85;
  // often the id a fill was already heard under: the answer that claims it (TEAL-1150)
  const heard = state.journals
    .filter((j) => holder && j.account === holder.account && j.symbol === holder.symbol && j.leg === holder.leg)
    .flatMap((j) => [...j.fills, ...(j.landedFills ?? [])])
    .flatMap((fill) => (fill.sendId === undefined && fill.orderId !== undefined ? [fill.orderId] : []));
  return {
    ...(timedOut
      ? {}
      : {
          venueOrderIds:
            heard.length > 0 && rng.chance(0.6)
              ? [rng.pick(heard)]
              : holder?.venueOrderIds.length && rng.chance(0.6)
                ? [holder.venueOrderIds[0]]
                : [`v${++world.seq}`],
        }),
    readAfter: timedOut ? at + 10 : at,
    ...(accepted === undefined ? {} : { accepted }),
    ...(confirm
      ? {
          confirmedBracket: {
            stop: rng.chance(exact) ? stop : stop + 1,
            scope: rng.chance(exact) ? ('order' as const) : rng.pick(['position', 'unknown'] as const),
            replacesPrevious: rng.chance(exact),
          },
        }
      : {}),
  };
};

const genAmend = (rng: Rng, u: Universe, state: EnforcedRiskReservations, world: World): ReservationAmend => {
  // hosts amend a row they can see: one the ledger holds by venue or client id
  const held = state.sends.filter((r) => !r.closeOnly && (r.venueOrderIds.length > 0 || r.clientIds.length > 0));
  const r = held.length > 0 && rng.chance(0.9) ? rng.pick(held) : undefined;
  const taken = state.sends.flatMap((s) => [s.sendId, ...(s.pendingAmends ?? []).map((a) => a.amendId)]);
  const amendId = taken.length > 0 && rng.chance(0.05) ? rng.pick(taken) : `a${++world.seq}`;
  const side = r?.side ?? (rng.chance(0.5) ? OrderSide.Buy : OrderSide.Sell);
  const unclaimed = state.journals.flatMap((j) =>
    j.fills.flatMap((fill) => (fill.sendId === undefined && fill.orderId !== undefined ? [fill.orderId] : [])),
  );
  // a row may name an unanswered order, known by its client id, under the id its fills were heard with
  const venueOrderId = r?.venueOrderIds.length
    ? rng.pick(r.venueOrderIds)
    : unclaimed.length > 0 && rng.chance(0.5)
      ? rng.pick(unclaimed)
      : `v${++world.seq}`;
  const clientOrderId =
    r?.clientIds.length && (r.venueOrderIds.length === 0 || rng.chance(0.5)) ? r.clientIds[0] : undefined;
  const stopOnly = r !== undefined && rng.chance(world.stops ? 0.85 : 0.4);
  const price = stopOnly ? r.price : priceNear(rng, u, 2);
  // a stop-only amend keeps the entry's own terms (`admitEntryStopAmend`)
  const trigger = stopOnly ? r.trigger : rng.chance(0.15) ? priceNear(rng, u, 2) : undefined;
  const bracket = rng.next();
  return {
    amendId,
    venueOrderId,
    ...(clientOrderId === undefined ? {} : { clientOrderId }),
    account: r?.account ?? u.account,
    symbol: r?.symbol ?? u.symbol,
    side,
    leg: r && rng.chance(0.95) ? r.leg : legOfSide(u.hedged, rng.chance(0.85) ? side : otherSide(side)),
    price,
    marketFilled: stopOnly ? r.marketFilled : rng.chance(0.3),
    ...(trigger === undefined ? {} : { trigger }),
    nativeFilled: rng.chance(0.04) ? NaN : rng.chance(0.6) ? 0 : lotsOf(rng, u, 5),
    nativeRemaining: lotsOf(rng, u),
    ...(stopOnly || bracket < 0.3 ? { bracketStop: rng.chance(0.15) ? null : stopFor(rng, u, side, price) } : {}),
  };
};

const genFill = (rng: Rng, u: Universe, state: EnforcedRiskReservations, world: World): Op => {
  const r = state.sends.length > 0 && rng.chance(0.75) ? rng.pick(state.sends) : undefined;
  const side = r && rng.chance(0.85) ? r.side : rng.chance(0.5) ? OrderSide.Buy : OrderSide.Sell;
  const leg = r && rng.chance(0.9) ? r.leg : legOfSide(u.hedged, side);
  const nativeSize = lotsOf(rng, u, 8);
  const byVenue = r?.venueOrderIds.length && rng.chance(0.7) ? rng.pick(r.venueOrderIds) : undefined;
  const byClient = r?.clientIds.length && rng.chance(0.4) ? rng.pick(r.clientIds) : undefined;
  const signed = signedMove(leg, side, nativeSize);
  const positionBefore = rng.chance(0.06) ? null : world[leg];
  // the store may hear the position before or after the fill event
  if (rng.chance(0.5)) land(world, leg, signed);
  else world.pending.push({ leg, signed });
  return {
    op: 'recordFill',
    event: {
      account: r?.account ?? u.account,
      symbol: r?.symbol ?? u.symbol,
      leg,
      side,
      nativeSize,
      price: r && rng.chance(0.7) ? r.price : priceNear(rng, u, 2),
      ...(byVenue !== undefined ? { orderId: byVenue } : rng.chance(0.3) ? { orderId: `x${++world.seq}` } : {}),
      ...(byClient !== undefined ? { clientOrderId: byClient } : {}),
      heardAt: tick(rng, world),
    },
    positionBefore,
  };
};

const landSome = (rng: Rng, world: World) => {
  const still: World['pending'] = [];
  for (const fill of world.pending) {
    if (rng.chance(0.6)) land(world, fill.leg, fill.signed);
    else still.push(fill);
  }
  world.pending = still;
};

const genRead = (rng: Rng, u: Universe, state: EnforcedRiskReservations, world: World): Op => {
  const issuedAt = rng.chance(0.15) ? Math.max(0, world.clock - rng.int(1, 6)) : tick(rng, world);
  const orders: ReservationVenueRead['orders'][number][] = [];
  for (const r of state.sends) {
    if (!rng.chance(0.55)) continue;
    const id = r.venueOrderIds.length > 0 ? rng.pick(r.venueOrderIds) : `v${++world.seq}`;
    // a stop-edit run's rows are often read back with their stop gone
    const stop = world.stops && (r.lateConfirmable || r.confirmedBracket) ? rng.range(0.3, 0.6) : rng.next();
    orders.push({
      id,
      status: rng.chance(world.stops ? 0.85 : 0.6)
        ? rng.pick([OrderStatus.Open, OrderStatus.Open, OrderStatus.Updating, OrderStatus.Canceling])
        : rng.pick([OrderStatus.Closed, OrderStatus.Canceled]),
      side: r.side,
      ...(r.clientIds.length > 0 && rng.chance(0.5) ? { clientOrderId: r.clientIds[0] } : {}),
      ...(r.closeOnly && rng.chance(0.7) ? { reduceOnly: true } : rng.chance(0.1) ? { reduceOnly: false } : {}),
      ...(rng.chance(0.05) ? { close: true } : {}),
      // `Object.hasOwn(order, 'stopLoss')` is the evidence: a row may carry none, a stop, or an explicit null
      ...(stop < 0.3 ? { stopLoss: stopFor(rng, u, r.side, r.price) } : stop < 0.45 ? { stopLoss: null as never } : {}),
    });
  }
  if (rng.chance(0.3)) {
    orders.push({
      id: `x${++world.seq}`,
      status: OrderStatus.Open,
      side: rng.chance(0.5) ? OrderSide.Buy : OrderSide.Sell,
      ...(rng.chance(0.3) ? { reduceOnly: true } : {}),
    });
  }
  landSome(rng, world);
  return { op: 'applyVenueRead', ...tradeOf(rng, u), read: { issuedAt, orders, positions: positionsOf(rng, world) } };
};

/** Cumulative odds of each operation: send, answer, refusal, clear, amend, fill, position frame (the rest: a read). */
const ODDS = [0.2, 0.36, 0.43, 0.48, 0.62, 0.78, 0.9];
const STOP_ODDS = [0.1, 0.4, 0.44, 0.46, 0.7, 0.78, 0.84];

const genOp = (rng: Rng, u: Universe, state: EnforcedRiskReservations, world: World): Op => {
  const roll = rng.next();
  // a settled stop amend's own answer is what a stop-edit run is waiting for (TEAL-479)
  const late = state.sends.flatMap((r) => (r.lateConfirmable ? [r.lateConfirmable.amendId] : []));
  if (world.stops && late.length > 0 && roll < 0.7) {
    const id = rng.pick(late);
    if (roll < 0.45) return { op: 'acknowledgeSend', id, ack: genAck(rng, state, world, id) };
    if (roll < 0.55) return { op: 'releaseNotSent', id };
    return genRead(rng, u, state, world);
  }
  const [send, answer, refusal, clear, amend, fill, frame] = world.stops ? STOP_ODDS : ODDS;
  if (roll < send || state.sends.length === 0) return { op: 'reserveSend', send: genSend(rng, u, state, world) };
  // beside a send, from the position the host reads as it reserves
  if (rng.chance(0.08)) {
    const { account, symbol, leg } = rng.pick(state.sends);
    const position = positionsOf(rng, world)[leg] ?? null;
    return { op: 'openFillJournal', baseline: { account, symbol, leg, position, at: tick(rng, world) } };
  }
  if (roll < answer) {
    const id = pickId(rng, state, world);
    return { op: 'acknowledgeSend', id, ack: genAck(rng, state, world, id) };
  }
  if (roll < refusal) return { op: 'releaseNotSent', id: pickId(rng, state, world) };
  if (roll < clear) {
    const sendId = rng.chance(0.9) ? rng.pick(state.sends).sendId : `gone${world.seq}`;
    return { op: 'clearReservation', sendId, at: tick(rng, world) };
  }
  if (roll < amend) return { op: 'reserveAmend', amend: genAmend(rng, u, state, world) };
  if (roll < fill) return genFill(rng, u, state, world);
  if (roll < frame) {
    landSome(rng, world);
    return { op: 'absorbFills', ...tradeOf(rng, u), positions: positionsOf(rng, world) };
  }
  return genRead(rng, u, state, world);
};

/** Draws `count` operations, applying each so the next can name what the ledger now holds. */
const genOps = (rng: Rng, u: Universe, count: number, from: EnforcedRiskReservations = NO_RESERVATIONS) => {
  const world: World = {
    clock: rng.int(0, 5),
    seq: 0,
    long: 0,
    short: 0,
    net: 0,
    pending: [],
    stops: rng.chance(0.4),
  };
  if (rng.chance(0.4))
    land(world, legOfSide(u.hedged, rng.chance(0.5) ? OrderSide.Buy : OrderSide.Sell), lotsOf(rng, u, 20));
  const ops: Op[] = [];
  let state = from;
  for (let i = 0; i < count; i += 1) {
    const op = genOp(rng, u, state, world);
    ops.push(op);
    const next = step(state, op);
    if ('state' in next) state = next.state;
  }
  return { ops, state };
};

const plainUniverse = (rng: Rng): Universe => {
  const tick = rng.pick([0.1, 0.5, 0.01, 1]);
  return {
    account: 'acct',
    symbol: 'SYM',
    hedged: rng.chance(0.35),
    center: Math.round((rng.pick([100, 2500, 30_000, 1.2345]) * rng.range(0.9, 1.1)) / tick) * tick,
    tick,
    lot: rng.pick([0.001, 0.01, 1, 0.1]),
    rows: Array.from({ length: rng.int(0, 3) }, (_, i) => ({
      id: `row${i}`,
      ...(rng.chance(0.5) ? { clientOrderId: `rc${i}` } : {}),
      side: rng.chance(0.5) ? OrderSide.Buy : OrderSide.Sell,
    })),
    algoIds: [],
  };
};

/** A generated book as a host's rows look: some carry their client id, some conditionals a limit price. */
const hostBook = (rng: Rng): BookSpec => {
  const book = genBook(rng);
  const orders = book.orders.map((o) => {
    const client = rng.chance(0.35) ? { clientOrderId: `c-${o.id}` } : {};
    const limited =
      o.type !== OrderType.Limit && o.type !== OrderType.Market && rng.chance(0.3)
        ? { extra: { conditionalOrderPrice: rng.chance(0.8) ? o.price : NaN } }
        : {};
    return { ...o, ...client, ...limited };
  });
  return { ...book, orders };
};

const bookUniverse = (book: BookSpec): Universe => ({
  account: 'acct',
  symbol: book.ctx.market.symbol,
  hedged: book.positions.some((p) => p.positionMode === PositionMode.Hedged),
  center: book.referencePrice ?? 100,
  tick: book.ctx.market.precision.price,
  lot: book.ctx.market.precision.amount,
  rows: book.orders.map((o) => ({
    id: o.id,
    ...(o.clientOrderId === undefined ? {} : { clientOrderId: o.clientOrderId }),
    side: o.side,
  })),
  algoIds: (book.extraEntries ?? []).flatMap((e) => (e.id === undefined ? [] : [e.id])),
});

/** A ledger for a book, as a host builds one: resting rows reserved at a gate, then its sends and evidence. */
const genLedger = (rng: Rng, book: BookSpec) => {
  const u = bookUniverse(book);
  let state: EnforcedRiskReservations = NO_RESERVATIONS;
  if (rng.chance(0.6)) {
    state = reserveRestingEntries(state, buildBook(book), u.account, u.symbol, { at: rng.int(0, 5), hedged: u.hedged });
  }
  return genOps(rng, u, rng.int(0, 12), state).state;
};

const ODD = ['a"b', 'back\\slash', 'line\nbreak', 'tab\t', '\u0001ctl', 'é', '😀', '', 'plain', ' ', '\u007f'];

export const RESERVATION_FAMILIES: Record<string, Family> = {
  reservationSequence: {
    cases: 3000,
    input: (rng) => {
      if (rng.chance(0.7)) return { ops: genOps(rng, plainUniverse(rng), rng.int(5, 25)).ops };
      // a gate's first act on a book: reserve its resting rows, then the sends and evidence that follow
      const book = hostBook(rng);
      const u = bookUniverse(book);
      const resting = { at: rng.int(0, 5), hedged: u.hedged };
      const from = reserveRestingEntries(NO_RESERVATIONS, buildBook(book), u.account, u.symbol, resting);
      return { book, resting, ops: genOps(rng, u, rng.int(5, 25), from).ops };
    },
    run: ({
      book,
      resting,
      ops,
    }: {
      book?: BookSpec;
      resting?: { at: number; hedged: boolean };
      ops: readonly Op[];
    }) => {
      if (!book || !resting) return replay(ops).out;
      const from = reserveRestingEntries(NO_RESERVATIONS, buildBook(book), 'acct', book.ctx.market.symbol, resting);
      return [from, ...replay(ops, from).out];
    },
  },
  withReservations: {
    cases: 2500,
    input: (rng) => {
      const book = hostBook(rng);
      return {
        book,
        state: genLedger(rng, book),
        account: rng.chance(0.92) ? 'acct' : 'other',
        symbol: rng.chance(0.95) ? book.ctx.market.symbol : 'ALT',
      };
    },
    run: ({
      book,
      state,
      account,
      symbol,
    }: {
      book: BookSpec;
      state: EnforcedRiskReservations;
      account: string;
      symbol: string;
    }) => bookOut(withReservations(buildBook(book), state, account, symbol)),
  },
  reserveRestingEntries: {
    cases: 1500,
    input: (rng) => {
      const book = hostBook(rng);
      const u = bookUniverse(book);
      return {
        book,
        state: rng.chance(0.5) ? NO_RESERVATIONS : genOps(rng, u, rng.int(1, 8)).state,
        account: rng.chance(0.92) ? 'acct' : 'other',
        symbol: rng.chance(0.95) ? book.ctx.market.symbol : 'ALT',
        options: { at: rng.int(0, 20), hedged: rng.chance(0.85) ? u.hedged : !u.hedged },
      };
    },
    run: ({
      book,
      state,
      account,
      symbol,
      options,
    }: {
      book: BookSpec;
      state: EnforcedRiskReservations;
      account: string;
      symbol: string;
      options: { at: number; hedged: boolean };
    }) => reserveRestingEntries(state, buildBook(book), account, symbol, options),
  },
  restingSendId: {
    cases: 200,
    input: (rng) => ({
      account: rng.chance(0.5) ? rng.pick(ODD) : 'acct',
      symbol: rng.chance(0.5) ? rng.pick(ODD) : 'BTC/USDT:USDT',
      venueOrderId: rng.chance(0.5) ? rng.pick(ODD) : `${rng.int(1, 1e9)}`,
    }),
    run: ({ account, symbol, venueOrderId }: { account: string; symbol: string; venueOrderId: string }) =>
      restingSendId(account, symbol, venueOrderId),
  },
};

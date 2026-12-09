import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook, EnforcedRiskWorkingEntry } from './enforcedRisk';

import { OrderSide, OrderStatus, OrderType } from '@tealstreet/safe-cex/src/types';
import { isWorkingOpeningOrder } from './enforcedRisk';

/**
 * Every opening send the gate admits, reserved against the enforced-risk budget (design §4.4).
 * The host writes the reservation in the same synchronous step as the admitting check. A
 * reservation is released only on evidence tied to that send, never on a timer or on
 * unattributed position growth:
 *
 * 1. not sent: a throw before the send, or a definitive venue refusal (`releaseNotSent`);
 * 2. its own live row only deduplicates (`withReservations`): row and reservation count once, never
 *    both, one row deduplicates at most one reservation, and a row that fills, shrinks or leaves
 *    releases nothing;
 * 3. its own fills, matched by order id, once the store position has absorbed all of them (`absorbFills`);
 * 4. a fresh venue read issued no earlier than `readAfter` showing its order absent or final, with the
 *    positions read issued after it already in the store (`applyVenueRead`);
 * 5. the trader's Clear (`clearReservation`).
 *
 * Every amend of a resting opening order reserves too (`reserveAmend`), and so does every resting
 * opening order no send holds (`reserveRestingEntries`). Pure state: the host keeps it in memory, so a
 * reload drops it; the first gate after load reserves the resting orders again.
 */

/** The terms a reservation is priced at; the walk re-prices them at the current stops. */
export interface ReservationTerms {
  /** The assumed fill `F′`: the limit, or a market leg's expected fill. */
  readonly price: number;
  /** Everything the send may fill, in native units. */
  readonly nativeSize: number;
  readonly marketFilled: boolean;
  /** A conditional send's activation trigger: the walk places it there, as it does a working conditional. */
  readonly trigger?: number;
  /** Set by an amend: a row covers these terms only once it shows their price (and trigger). */
  readonly amended?: true;
}

/** The position a fill moves: one-way mode's signed net size, or a hedge mode leg. */
export type ReservationLeg = 'net' | 'long' | 'short';

/** An amend not yet answered. */
export interface ReservationPendingAmend {
  /** Its admission key, minted by the host and unique like a send id. */
  readonly amendId: string;
  /** The order's terms once it applies, at its worst. */
  readonly terms: ReservationTerms;
}

export interface EnforcedRiskReservation extends ReservationTerms {
  /** The admission key: one per send, scaled leg, chase or TWAP. */
  readonly sendId: string;
  /**
   * Ids the venue returns as an order's `id`, in the venue's exact format: from the ack, an amend or a
   * resting row. Only these prove the order absent from a fresh read (rule 4).
   */
  readonly venueOrderIds: readonly string[];
  /**
   * Ids the host minted: the client order id it sent (matched against a row's or fill's
   * `clientOrderId`) and a chase or TWAP algo id (matched against an `extraEntries` id). A local intent
   * id may sit here too. They find the order; they never prove it absent.
   */
  readonly clientIds: readonly string[];
  readonly account: string;
  readonly symbol: string;
  readonly side: OrderSide;
  /** The position leg its fills move: `net` in one-way mode, its own side's leg in hedge mode. */
  readonly leg: ReservationLeg;
  /**
   * Set when the send was answered or timed out: the earliest issue time of a venue read that can
   * release it, at least one venue round trip later. Absent while it is in flight.
   */
  readonly readAfter?: number;
  /** Native size of its own fills the store position has absorbed. */
  readonly absorbedNative: number;
  /** Reserved over an order that already existed: what it had filled, which the position already counts. */
  readonly filledBeforeReserved?: number;
  /**
   * Amends not yet answered, oldest first. While any is pending, the terms above are the newest one's at
   * the largest size any layer holds, each layer counts on its own, and no venue read can release it.
   */
  readonly pendingAmends?: readonly ReservationPendingAmend[];
  /** Present while amends are pending: the terms with none of them applied, null when an amend created it. */
  readonly settled?: ReservationTerms | null;
}

export interface ReservationFill {
  /** The reservation it belongs to; absent for a fill of any other order on the trade. */
  readonly sendId?: string;
  /** A cleared send's fill: still counted as a filled lot on this side until the position holds it. */
  readonly clearedSide?: OrderSide;
  /** Signed move it makes in its leg's position. */
  readonly signedNative: number;
  readonly price: number;
  /** When the host heard it, on the clock `readAfter` and venue reads use. */
  readonly heardAt: number;
}

/**
 * Every fill heard on one trade leg since `baseline`, the store position before the first of them.
 * Null baseline: a fill had an unreadable size, or a released send may have filled unheard, so nothing
 * absorbs until a venue read resyncs it. It outlives the leg's sends while it holds fills or is blind.
 */
export interface ReservationFillJournal {
  readonly account: string;
  readonly symbol: string;
  readonly leg: ReservationLeg;
  readonly baseline: number | null;
  /**
   * The baseline may hold executions up to this time: when it was read, the latest absorbed fill, or
   * what made it null. Only a venue read issued no earlier resyncs it.
   */
  readonly baselineAt: number;
  readonly fills: readonly ReservationFill[];
}

export interface EnforcedRiskReservations {
  readonly sends: readonly EnforcedRiskReservation[];
  readonly journals: readonly ReservationFillJournal[];
}

export const NO_RESERVATIONS: EnforcedRiskReservations = { sends: [], journals: [] };

/** Store or venue positions by leg; null or missing when unknown. */
export type ReservationLegPositions = Partial<Record<ReservationLeg, number | null>>;

/** A reservation the ledger refuses to write: the host must not send it as admitted. */
export class EnforcedRiskReservationError extends Error {
  constructor(
    readonly code: 'alreadyReserved' | 'hedgeCloser',
    message: string,
  ) {
    super(message);
    this.name = 'EnforcedRiskReservationError';
  }
}

type Trade = { readonly account: string; readonly symbol: string };
type TradeLeg = Trade & { readonly leg: ReservationLeg };
type OrderIds = { readonly id?: string; readonly clientOrderId?: string };
const onTrade = (account: string, symbol: string) => (item: Trade) =>
  item.account === account && item.symbol === symbol;
const onLeg =
  ({ account, symbol, leg }: TradeLeg) =>
  (item: TradeLeg) =>
    onTrade(account, symbol)(item) && item.leg === leg;
const validPrice = (price: number | undefined): price is number =>
  typeof price === 'number' && Number.isFinite(price) && price > 0;
const validSize = (size: number) => Number.isFinite(size) && size >= 0;
const knownPosition = (at: number | null | undefined): at is number => typeof at === 'number' && Number.isFinite(at);
/** Its order, by venue id or by the client id the host minted. */
const isOrderOf = (r: EnforcedRiskReservation, { id, clientOrderId }: OrderIds) =>
  (id !== undefined && r.venueOrderIds.includes(id)) ||
  (clientOrderId !== undefined && r.clientIds.includes(clientOrderId));
const ownFills = (state: EnforcedRiskReservations, sendId: string) =>
  state.journals.flatMap((journal) => journal.fills.filter((fill) => fill.sendId === sendId));
const sumAbs = (fills: readonly ReservationFill[]) =>
  fills.reduce((total, fill) => total + Math.abs(fill.signedNative), 0);
/** Float noise relative to the magnitudes compared: never enough to cover a real lot. */
const near = (a: number, b: number, scale: number) => Math.abs(a - b) <= 1e-9 * Math.max(1, scale);
/** Float noise relative to a size alone, so a reservation of any positive size still counts. */
const noise = (size: number) => 1e-9 * Math.abs(size);
const signedMove = (leg: ReservationLeg, side: OrderSide, size: number) =>
  (leg === 'short') === (side === OrderSide.Sell) ? size : -size;
/** The side whose order makes this move in the leg. */
const sideOfMove = (leg: ReservationLeg, signed: number) =>
  (leg === 'short') === signed > 0 ? OrderSide.Sell : OrderSide.Buy;
/** Hedge mode: a buy opens only the long leg, a sell only the short one. */
const closesLeg = (side: OrderSide, leg: ReservationLeg) =>
  leg !== 'net' && (leg === 'long') !== (side === OrderSide.Buy);
const union = (ids: readonly string[], more: readonly (string | undefined)[]) => [
  ...new Set([...ids, ...more.filter((id): id is string => id !== undefined)]),
];

/** What a held send may still fill that no heard fill explains. */
const unexplained = (state: EnforcedRiskReservations, r: EnforcedRiskReservation) =>
  r.nativeSize - r.absorbedNative - sumAbs(ownFills(state, r.sendId));

const termsOf = ({ price, nativeSize, marketFilled, trigger, amended }: ReservationTerms): ReservationTerms => ({
  price,
  nativeSize,
  marketFilled,
  ...(trigger === undefined ? {} : { trigger }),
  ...(amended ? { amended } : {}),
});

const idTaken = (state: EnforcedRiskReservations, id: string) =>
  state.sends.some((r) => r.sendId === id || r.pendingAmends?.some((a) => a.amendId === id));

const assertOpening = (id: string, side: OrderSide, leg: ReservationLeg) => {
  if (closesLeg(side, leg)) {
    throw new EnforcedRiskReservationError(
      'hedgeCloser',
      `enforced risk: ${id} ${side}s on the ${leg} leg, which closes it; only openings reserve`,
    );
  }
};

const replaceSend = (
  state: EnforcedRiskReservations,
  r: EnforcedRiskReservation,
  next: EnforcedRiskReservation,
): EnforcedRiskReservations => ({ ...state, sends: state.sends.map((o) => (o === r ? next : o)) });

/** The terms its order holds with no pending amend applied; null when an amend created it. */
const settledTerms = (r: EnforcedRiskReservation): ReservationTerms | null =>
  r.pendingAmends ? (r.settled ?? null) : termsOf(r);

/** Every set of terms its order may rest at, oldest first: the settled ones, then each pending amend's. */
const layersOf = (r: EnforcedRiskReservation): readonly ReservationTerms[] =>
  r.pendingAmends ? [...(r.settled ? [r.settled] : []), ...r.pendingAmends.map((a) => a.terms)] : [termsOf(r)];

/**
 * Sets a reservation's terms from its settled terms and pending amends: the newest amend's, at the
 * largest size any of them holds. Null: nothing is left to hold.
 */
const withTerms = (
  r: EnforcedRiskReservation,
  settled: ReservationTerms | null,
  pending: readonly ReservationPendingAmend[],
): EnforcedRiskReservation | null => {
  const {
    pendingAmends: _pa,
    settled: _s,
    price: _p,
    nativeSize: _n,
    marketFilled: _m,
    trigger: _t,
    amended: _a,
    ...rest
  } = r;
  if (pending.length === 0) return settled ? { ...rest, ...termsOf(settled) } : null;
  const nativeSize = Math.max(settled?.nativeSize ?? 0, ...pending.map((a) => a.terms.nativeSize));
  return {
    ...rest,
    ...termsOf({ ...pending[pending.length - 1].terms, nativeSize }),
    pendingAmends: pending,
    settled,
  };
};

/**
 * A send leaves: its fills stay in their journals, as fills of an order no reservation holds. A cleared
 * send's fills keep counting on its side until the position holds them.
 */
const withoutSends = (
  state: EnforcedRiskReservations,
  gone: ReadonlySet<string>,
  countFills = false,
): EnforcedRiskReservations => {
  if (gone.size === 0) return state;
  const sideOf = new Map(state.sends.map((r) => [r.sendId, r.side]));
  const unowned = (fill: ReservationFill): ReservationFill => {
    if (fill.sendId === undefined || !gone.has(fill.sendId)) return fill;
    const { sendId, ...rest } = fill;
    const side = sideOf.get(sendId);
    return countFills && side !== undefined ? { ...rest, clearedSide: side } : rest;
  };
  return dropSettledJournals({
    sends: state.sends.filter((r) => !gone.has(r.sendId)),
    journals: state.journals.map((journal) => ({ ...journal, fills: journal.fills.map(unowned) })),
  });
};

/**
 * A journal is dropped only when it holds no fill, is not blind and its leg holds no send: the next
 * fill's baseline then misses nothing a send could be credited with.
 */
const dropSettledJournals = (state: EnforcedRiskReservations): EnforcedRiskReservations => {
  const journals = state.journals.filter(
    (journal) => journal.fills.length > 0 || journal.baseline === null || state.sends.some(onLeg(journal)),
  );
  return journals.length === state.journals.length ? state : { ...state, journals };
};

/** Fully filled and every fill absorbed: the position now counts all of it. */
const releaseAbsorbed = (state: EnforcedRiskReservations): EnforcedRiskReservations => {
  const done = state.sends.filter(
    (r) =>
      ownFills(state, r.sendId).length === 0 &&
      r.absorbedNative > 0 &&
      r.nativeSize - r.absorbedNative <= noise(r.nativeSize) &&
      !r.pendingAmends,
  );
  return withoutSends(state, new Set(done.map((r) => r.sendId)));
};

export type NewReservation = Omit<
  EnforcedRiskReservation,
  'venueOrderIds' | 'absorbedNative' | 'readAfter' | 'pendingAmends' | 'settled' | 'amended' | 'filledBeforeReserved'
> & { readonly venueOrderIds?: readonly string[] };

/**
 * Admission: call in the same synchronous step as the `enforceOpeningRisk` that admitted the send,
 * with no await between, so a second send never reads the budget without it. One per scaled leg.
 * Only openings reserve: in hedge mode a send that closes its leg throws (`hedgeCloser`), whether or
 * not it is reduce-only, because its fills would move a leg the ledger reads as untouched.
 */
export const reserveSend = (state: EnforcedRiskReservations, send: NewReservation): EnforcedRiskReservations => {
  if (idTaken(state, send.sendId)) {
    throw new EnforcedRiskReservationError('alreadyReserved', `enforced risk: send ${send.sendId} is already reserved`);
  }
  assertOpening(send.sendId, send.side, send.leg);
  return {
    ...state,
    sends: [...state.sends, { ...send, venueOrderIds: send.venueOrderIds ?? [], absorbedNative: 0 }],
  };
};

const amendHolder = (state: EnforcedRiskReservations, amendId: string) =>
  state.sends.find((r) => r.pendingAmends?.some((a) => a.amendId === amendId));

export interface ReservationAck {
  /** Venue order ids the answer carried, in the venue's exact format. */
  readonly venueOrderIds?: readonly string[];
  readonly readAfter: number;
  /** An amend the venue definitively accepted; absent when it timed out or the answer says nothing. */
  readonly accepted?: boolean;
}

/**
 * A send or an amend was answered or timed out: bind its venue ids and the earliest read that can
 * release it. An amend's answer settles it and every older one, since the venue applies an order's
 * amends in the order sent. Accepted, its terms are the order's; otherwise it may not have applied,
 * so the size stays the largest any of them held.
 */
export const acknowledgeSend = (
  state: EnforcedRiskReservations,
  id: string,
  ack: ReservationAck,
): EnforcedRiskReservations => {
  const holder = amendHolder(state, id) ?? state.sends.find((r) => r.sendId === id);
  if (!holder) return state;
  const answered = {
    ...holder,
    venueOrderIds: union(holder.venueOrderIds, ack.venueOrderIds ?? []),
    readAfter: Math.max(holder.readAfter ?? -Infinity, ack.readAfter),
  };
  const pending = holder.pendingAmends ?? [];
  const at = pending.findIndex((a) => a.amendId === id);
  if (at < 0) return replaceSend(state, holder, answered);
  const folded = [
    ...(ack.accepted ? [] : [holder.settled?.nativeSize ?? 0]),
    ...pending.slice(0, at + 1).map((a) => a.terms.nativeSize),
  ];
  const settled = {
    ...pending[at].terms,
    nativeSize: ack.accepted ? pending[at].terms.nativeSize : Math.max(...folded),
  };
  return replaceSend(state, holder, withTerms(answered, settled, pending.slice(at + 1)) ?? answered);
};

/**
 * Rule 1: nothing reached the venue. A refused amend reverts only itself, never the send before it; an
 * amend that created its reservation leaves it, and its order's heard fills keep counting until the
 * position holds them. A send whose own fills were heard did reach the venue: only rule 3, 4 or 5
 * releases it then.
 */
export const releaseNotSent = (state: EnforcedRiskReservations, id: string): EnforcedRiskReservations => {
  const holder = amendHolder(state, id);
  if (holder) {
    const pending = (holder.pendingAmends ?? []).filter((a) => a.amendId !== id);
    const next = withTerms(holder, holder.settled ?? null, pending);
    return next ? replaceSend(state, holder, next) : withoutSends(state, new Set([holder.sendId]), true);
  }
  const r = state.sends.find((o) => o.sendId === id);
  if (!r || r.absorbedNative > 0 || ownFills(state, id).length > 0) return state;
  return withoutSends(state, new Set([id]));
};

const mayHaveFilledUnheard = (state: EnforcedRiskReservations, r: EnforcedRiskReservation) =>
  unexplained(state, r) > noise(r.nativeSize);

/** A released send's unheard fills may sit in the position, where they would read as another send's. */
const blindLeg = (state: EnforcedRiskReservations, leg: TradeLeg, at: number): EnforcedRiskReservations => {
  const ours = onLeg(leg);
  if (!state.journals.some(ours)) {
    const { account, symbol } = leg;
    return {
      ...state,
      journals: [...state.journals, { account, symbol, leg: leg.leg, baseline: null, baselineAt: at, fills: [] }],
    };
  }
  return {
    ...state,
    journals: state.journals.map((journal) =>
      ours(journal) ? { ...journal, baseline: null, baselineAt: Math.max(journal.baselineAt, at) } : journal,
    ),
  };
};

/**
 * Rule 5: the trader checked the venue at `at` and cleared it. Its heard fills the position does not
 * hold yet keep counting. If it may have filled unheard, its leg absorbs nothing until a read after `at`,
 * and the leg's unowned fills that move its side count too: a fill heard before its ids were bound is
 * one of them.
 */
export const clearReservation = (
  state: EnforcedRiskReservations,
  sendId: string,
  at: number,
): EnforcedRiskReservations => {
  const r = state.sends.find((o) => o.sendId === sendId);
  if (!r) return state;
  const cleared = withoutSends(state, new Set([sendId]), true);
  if (!mayHaveFilledUnheard(state, r)) return cleared;
  const ours = onLeg(r);
  const counted = (fill: ReservationFill): ReservationFill =>
    fill.sendId === undefined && fill.clearedSide === undefined && sideOfMove(r.leg, fill.signedNative) === r.side
      ? { ...fill, clearedSide: r.side }
      : fill;
  return blindLeg(
    { ...cleared, journals: cleared.journals.map((j) => (ours(j) ? { ...j, fills: j.fills.map(counted) } : j)) },
    r,
    at,
  );
};

export interface ReservationAmend extends Omit<ReservationTerms, 'nativeSize' | 'amended'> {
  /** Its admission key: settle it with `acknowledgeSend` or `releaseNotSent` under this id. */
  readonly amendId: string;
  /** The order's id at the venue, in the venue's exact format. */
  readonly venueOrderId: string;
  /** The row's client order id, so an amend sent before the ack binds the venue id still finds its send. */
  readonly clientOrderId?: string;
  readonly account: string;
  readonly symbol: string;
  readonly side: OrderSide;
  readonly leg: ReservationLeg;
  /** What the order's row shows filled, native. Unreadable: the held send counts as wholly filled. */
  readonly nativeFilled: number;
  /** The order's full remaining after the amend, at its worst, from the same row. */
  readonly nativeRemaining: number;
}

/**
 * Any amend of a resting opening order, risk-adding or risk-lowering, reserved like a send: on a
 * cancel-and-replace venue the old row can leave before the replacement shows. Each amend is held on
 * its own, at the order's full new worst case, and its row covers it only once it shows the new terms.
 * Settle it under its `amendId` with `acknowledgeSend` or `releaseNotSent`.
 */
export const reserveAmend = (state: EnforcedRiskReservations, amend: ReservationAmend): EnforcedRiskReservations => {
  const { amendId, venueOrderId, clientOrderId, account, symbol, side, leg, nativeFilled, nativeRemaining, ...terms } =
    amend;
  if (idTaken(state, amendId) || idTaken(state, `amend:${amendId}`)) {
    throw new EnforcedRiskReservationError('alreadyReserved', `enforced risk: amend ${amendId} is already reserved`);
  }
  assertOpening(amendId, side, leg);
  const held = state.sends.find(
    (r) => onLeg({ account, symbol, leg })(r) && r.side === side && isOrderOf(r, { id: venueOrderId, clientOrderId }),
  );
  if (held) {
    // its order has filled at least what the row shows and what was heard
    const heard = held.absorbedNative + sumAbs(ownFills(state, held.sendId));
    const shown = validSize(nativeFilled)
      ? Math.max(0, nativeFilled - (held.filledBeforeReserved ?? 0))
      : held.nativeSize;
    const nativeSize = Math.max(heard, shown) + nativeRemaining;
    const pending = [
      ...(held.pendingAmends ?? []),
      { amendId, terms: { ...termsOf({ ...terms, nativeSize }), amended: true as const } },
    ];
    const bound = {
      ...held,
      venueOrderIds: union(held.venueOrderIds, [venueOrderId]),
      clientIds: union(held.clientIds, [clientOrderId]),
    };
    const amended = withTerms(bound, settledTerms(held), pending);
    return amended ? replaceSend(state, held, amended) : state;
  }
  // an order no send holds: what it filled before is already in the position
  const next = { ...termsOf({ ...terms, nativeSize: nativeRemaining }), amended: true as const };
  return {
    ...state,
    sends: [
      ...state.sends,
      {
        sendId: `amend:${amendId}`,
        venueOrderIds: [venueOrderId],
        clientIds: clientOrderId === undefined ? [] : [clientOrderId],
        account,
        symbol,
        side,
        leg,
        ...next,
        absorbedNative: 0,
        filledBeforeReserved: validSize(nativeFilled) ? nativeFilled : 0,
        pendingAmends: [{ amendId, terms: next }],
        settled: null,
      },
    ],
  };
};

/**
 * Reserves each resting opening order on the trade that no reservation holds: one placed with the mode
 * off, before a reload, or from another device. Its row can leave the store before the position holds
 * its fills, and it would then count nowhere. Call it when the trade's ledger starts, at the first gate
 * after load; calling it at every gate covers orders placed elsewhere since. `at` is when the rows were
 * read: a venue read issued no earlier can release it. It is released only by its own evidence, as a
 * send is. This app's Creating placeholders are skipped: their sends hold them.
 */
export const reserveRestingEntries = (
  state: EnforcedRiskReservations,
  book: EnforcedRiskBook,
  account: string,
  symbol: string,
  options: { readonly at: number; readonly hedged: boolean },
): EnforcedRiskReservations => {
  const ours = onTrade(account, symbol);
  let next = state;
  for (const order of book.orders) {
    if (order.status === OrderStatus.Creating || !isWorkingOpeningOrder(order, order.side)) continue;
    const sendId = `resting:${order.id}`;
    if (idTaken(next, sendId) || next.sends.some((r) => ours(r) && isOrderOf(r, order))) continue;
    const remaining = book.nativeRemaining(order);
    // an unreadable remaining refuses every opening while its row shows; one with nothing left adds nothing
    if (!validSize(remaining) || remaining === 0) continue;
    const conditional = order.type !== OrderType.Limit && order.type !== OrderType.Market;
    const limit = conditional ? order.extra?.conditionalOrderPrice : order.price;
    const price = validPrice(limit)
      ? limit
      : conditional
        ? order.price
        : order.type === OrderType.Market && validPrice(book.referencePrice)
          ? book.referencePrice
          : order.price;
    // native units scale with the row's own, so the row's filled converts by its remaining
    const filled =
      order.remaining > 0 && Number.isFinite(order.filled) && order.filled > 0
        ? (remaining * order.filled) / order.remaining
        : 0;
    next = {
      ...next,
      sends: [
        ...next.sends,
        {
          sendId,
          venueOrderIds: [order.id],
          clientIds: order.clientOrderId === undefined ? [] : [order.clientOrderId],
          account,
          symbol,
          side: order.side,
          leg: options.hedged ? (order.side === OrderSide.Buy ? 'long' : 'short') : 'net',
          price,
          nativeSize: remaining,
          marketFilled: order.type === OrderType.Market || (conditional && !validPrice(limit)),
          ...(conditional ? { trigger: order.price } : {}),
          readAfter: options.at,
          absorbedNative: 0,
          filledBeforeReserved: filled,
        },
      ],
    };
  }
  return next;
};

export interface ReservationFillEvent {
  readonly account: string;
  readonly symbol: string;
  readonly leg: ReservationLeg;
  readonly side: OrderSide;
  /** One execution, native; on a venue whose fill units are not verified the host records none. */
  readonly nativeSize: number;
  readonly price: number;
  /** The venue's order id. */
  readonly orderId?: string;
  readonly clientOrderId?: string;
  readonly heardAt: number;
}

/**
 * Journal one fill of any order on the trade, reduce-only included, whether or not a send is held:
 * every fill is needed to tell which ones the position holds, and a later send's baseline must not
 * miss one heard while nothing was held. `positionBefore` is the store's leg position as it is heard.
 */
export const recordFill = (
  state: EnforcedRiskReservations,
  event: ReservationFillEvent,
  positionBefore: number | null,
): EnforcedRiskReservations => {
  const { account, symbol, leg } = event;
  const owner = state.sends.find(
    (r) =>
      onLeg(event)(r) &&
      r.side === event.side &&
      isOrderOf(r, { id: event.orderId, clientOrderId: event.clientOrderId }),
  );
  const journal = state.journals.find(onLeg(event));
  const readable = Number.isFinite(event.nativeSize) && event.nativeSize > 0;
  const fill: ReservationFill = {
    ...(owner ? { sendId: owner.sendId } : {}),
    signedNative: readable ? signedMove(leg, event.side, event.nativeSize) : 0,
    price: event.price,
    heardAt: event.heardAt,
  };
  const baseline = journal ? journal.baseline : knownPosition(positionBefore) ? positionBefore : null;
  const next: ReservationFillJournal = {
    account,
    symbol,
    leg,
    // an unreadable size leaves the running total unknown until a venue read
    baseline: readable ? baseline : null,
    baselineAt: journal && readable ? journal.baselineAt : Math.max(journal?.baselineAt ?? -Infinity, event.heardAt),
    fills: [...(journal?.fills ?? []), ...(readable ? [fill] : [])],
  };
  return {
    ...state,
    journals: journal ? state.journals.map((j) => (j === journal ? next : j)) : [...state.journals, next],
  };
};

/** Beyond this many fills in one journal, subsets are not enumerated: nothing absorbs until a resync. */
const MAX_JOURNAL_FILLS = 14;

/**
 * Fills certainly in the position: in every explanation of its move since the baseline, an explanation
 * being a subset of the heard fills plus unheard fills of held sends within `unheard`. The true one is
 * among them, so a fill credited here has landed, whichever fills landed first and whichever went unheard.
 */
const certainlyAbsorbed = (
  fills: readonly ReservationFill[],
  moved: number,
  unheard: { readonly min: number; readonly max: number },
  scale: number,
): Set<number> => {
  const n = fills.length;
  if (n === 0 || n > MAX_JOURNAL_FILLS) return new Set();
  const tolerance = noise(scale);
  let must = (1 << n) - 1;
  let any = false;
  for (let mask = 0; mask < 1 << n; mask++) {
    let sum = 0;
    for (let i = 0; i < n; i++) if (mask & (1 << i)) sum += fills[i].signedNative;
    const rest = moved - sum;
    if (rest < unheard.min - tolerance || rest > unheard.max + tolerance) continue;
    any = true;
    must &= mask;
    if (must === 0) break;
  }
  const absorbed = new Set<number>();
  if (any) for (let i = 0; i < n; i++) if (must & (1 << i)) absorbed.add(i);
  return absorbed;
};

/** How far held sends' unheard fills could have moved a leg: a reserved send only opens its own leg. */
const unheardRange = (
  state: EnforcedRiskReservations,
  held: readonly EnforcedRiskReservation[],
  leg: ReservationLeg,
) => {
  let min = 0;
  let max = 0;
  for (const r of held) {
    if (r.leg !== leg) continue;
    const move = signedMove(leg, r.side, Math.max(0, unexplained(state, r)));
    if (move < 0) min += move;
    else max += move;
  }
  return { min, max };
};

/**
 * Rule 3, on every store position frame while the trade holds a send or a journal: a held send's fill
 * is absorbed once the position certainly holds it. Every held send may have filled unheard up to what
 * its heard fills leave unexplained, so a move such a fill could explain never reads as another send's.
 */
export const absorbFills = (
  state: EnforcedRiskReservations,
  account: string,
  symbol: string,
  positions: ReservationLegPositions,
): EnforcedRiskReservations => {
  const ours = onTrade(account, symbol);
  const held = state.sends.filter(ours);
  const credit = new Map<string, number>();
  let changed = false;
  const journals = state.journals.map((journal) => {
    const now = positions[journal.leg];
    if (!ours(journal) || journal.baseline === null || !knownPosition(now)) return journal;
    const scale = Math.abs(now) + Math.abs(journal.baseline) + sumAbs(journal.fills);
    const unheard = unheardRange(state, held, journal.leg);
    const absorbed = certainlyAbsorbed(journal.fills, now - journal.baseline, unheard, scale);
    if (absorbed.size === 0) return journal;
    changed = true;
    let { baseline, baselineAt } = journal;
    for (const i of absorbed) {
      const fill = journal.fills[i];
      baseline += fill.signedNative;
      baselineAt = Math.max(baselineAt, fill.heardAt);
      if (fill.sendId !== undefined)
        credit.set(fill.sendId, (credit.get(fill.sendId) ?? 0) + Math.abs(fill.signedNative));
    }
    return { ...journal, baseline, baselineAt, fills: journal.fills.filter((_, i) => !absorbed.has(i)) };
  });
  if (!changed) return state;
  const sends = state.sends.map((r) => {
    const size = credit.get(r.sendId);
    return size === undefined ? r : { ...r, absorbedNative: r.absorbedNative + size };
  });
  return releaseAbsorbed(dropSettledJournals({ sends, journals }));
};

export interface ReservationVenueRead {
  /** When the open-orders read was issued, on the host's clock. */
  readonly issuedAt: number;
  /** The venue's answer: its open orders (trigger and algo lists included), and any terminal ones a lookup returned. */
  readonly orders: readonly (Pick<Order, 'id' | 'status' | 'side'> &
    Partial<Pick<Order, 'clientOrderId' | 'reduceOnly' | 'close'>>)[];
  /** The positions read issued after it, now in the store. */
  readonly positions: ReservationLegPositions;
}

const LIVE_AT_VENUE = new Set<string>([
  OrderStatus.Open,
  OrderStatus.Creating,
  OrderStatus.Updating,
  OrderStatus.Canceling,
]);

/**
 * Rule 4, once the positions read issued after the open-orders read has reached the store. Releases
 * each answered send with no pending amend whose leg the read's positions hold, when the read proves
 * its order gone: a send with a venue id when no live order carries that id or its client id, one
 * without (a timeout holding only its client id) only when no opening order is open on its side at
 * all. A read issued no earlier than a journal's `baselineAt` resyncs it: fills heard before the read
 * are in its positions. A send released while its leg's journal cannot resync, and that may have
 * filled unheard, blinds it.
 */
export const applyVenueRead = (
  state: EnforcedRiskReservations,
  account: string,
  symbol: string,
  read: ReservationVenueRead,
): EnforcedRiskReservations => {
  const ours = onTrade(account, symbol);
  const live = read.orders.filter((o) => LIVE_AT_VENUE.has(o.status));
  const gone = new Set(
    state.sends
      .filter(
        (r) =>
          ours(r) &&
          r.readAfter !== undefined &&
          read.issuedAt >= r.readAfter &&
          !r.pendingAmends &&
          knownPosition(read.positions[r.leg]),
      )
      .filter((r) =>
        r.venueOrderIds.length > 0
          ? !live.some((o) => isOrderOf(r, o))
          : !live.some((o) => o.side === r.side && !o.reduceOnly && !o.close),
      )
      .map((r) => r.sendId),
  );
  const credit = new Map<string, number>();
  const resynced = new Set<ReservationLeg>();
  const journals = state.journals.map((journal) => {
    const at = read.positions[journal.leg];
    if (!ours(journal) || !knownPosition(at) || read.issuedAt < journal.baselineAt) return journal;
    resynced.add(journal.leg);
    for (const fill of journal.fills) {
      if (fill.heardAt > read.issuedAt || fill.sendId === undefined) continue;
      credit.set(fill.sendId, (credit.get(fill.sendId) ?? 0) + Math.abs(fill.signedNative));
    }
    return {
      ...journal,
      baseline: at,
      baselineAt: read.issuedAt,
      fills: journal.fills.filter((fill) => fill.heardAt > read.issuedAt),
    };
  });
  const sends = state.sends.map((r) => {
    const size = credit.get(r.sendId);
    return size === undefined ? r : { ...r, absorbedNative: r.absorbedNative + size };
  });
  let result: EnforcedRiskReservations = { sends, journals };
  // with no journal on the leg the next one starts from the store, which holds this read's positions
  for (const r of sends) {
    if (!gone.has(r.sendId) || resynced.has(r.leg) || !mayHaveFilledUnheard(result, r)) continue;
    if (result.journals.some(onLeg(r))) result = blindLeg(result, r, read.issuedAt);
  }
  return releaseAbsorbed(dropSettledJournals(withoutSends(result, gone)));
};

/** A row shows amended terms once it carries their price (and trigger). */
const showsTerms = (terms: ReservationTerms, order: Order) => {
  const same = (a: number | undefined, b: number) => a !== undefined && near(a, b, Math.abs(b));
  if (terms.trigger === undefined) return same(order.price, terms.price);
  return (
    same(order.price, terms.trigger) && (terms.marketFilled || same(order.extra?.conditionalOrderPrice, terms.price))
  );
};

/** A row covers terms it shows: an unamended send's whatever the row's terms, an amend's once it carries them. */
const covers = (terms: ReservationTerms, order: Order) => !terms.amended || showsTerms(terms, order);

/**
 * The book the gate reads. Each held send counts once beside its own live row, and a row deduplicates
 * at most one reservation. Its heard fills not yet absorbed count as filled lots at their fill price.
 * Every set of terms its order may rest at (the settled terms, then each pending amend's) counts on its
 * own, less those fills and less its row where the row shows those terms. A row showing none, such as
 * the old terms during an amend, stays in the book at its own terms. A chase or TWAP entry in
 * `extraEntries` with the send's algo id deduplicates like a row. A cleared send's fills count until
 * the position holds them.
 */
export const withReservations = (
  book: EnforcedRiskBook,
  state: EnforcedRiskReservations,
  account: string,
  symbol: string,
): EnforcedRiskBook => {
  const ours = onTrade(account, symbol);
  const held = state.sends.filter(ours);
  const cleared = state.journals
    .filter(ours)
    .flatMap((journal) =>
      journal.fills.flatMap((fill) => (fill.clearedSide === undefined ? [] : [{ ...fill, side: fill.clearedSide }])),
    );
  if (held.length === 0 && cleared.length === 0) return book;
  const usedRows = new Set<Order>();
  const usedEntries = new Set<EnforcedRiskWorkingEntry>();
  const entries: EnforcedRiskWorkingEntry[] = [];
  for (const r of held) {
    const row = book.orders.find((o) => !usedRows.has(o) && isWorkingOpeningOrder(o, r.side) && isOrderOf(r, o));
    if (row) usedRows.add(row);
    const rowRemaining = row ? book.nativeRemaining(row) : 0;
    const entry = (book.extraEntries ?? []).find(
      (e) => !usedEntries.has(e) && e.side === r.side && e.id !== undefined && r.clientIds.includes(e.id),
    );
    if (entry) usedEntries.add(entry);
    const entryRemaining = entry && validSize(entry.nativeSize) ? entry.nativeSize : 0;
    const fills = ownFills(state, r.sendId);
    for (const fill of fills) {
      entries.push({
        side: r.side,
        price: validPrice(fill.price) ? fill.price : r.price,
        nativeSize: Math.abs(fill.signedNative),
        marketFilled: true,
      });
    }
    const filled = r.absorbedNative + sumAbs(fills);
    for (const layer of layersOf(r)) {
      const covered = entryRemaining + (row && covers(layer, row) && validSize(rowRemaining) ? rowRemaining : 0);
      const pending = layer.nativeSize - filled - covered;
      if (pending <= noise(layer.nativeSize)) continue;
      entries.push({
        side: r.side,
        price: layer.price,
        nativeSize: pending,
        marketFilled: layer.marketFilled,
        ...(layer.trigger === undefined ? {} : { trigger: layer.trigger }),
      });
    }
  }
  for (const fill of cleared) {
    entries.push({ side: fill.side, price: fill.price, nativeSize: Math.abs(fill.signedNative), marketFilled: true });
  }
  return { ...book, extraEntries: [...(book.extraEntries ?? []), ...entries] };
};

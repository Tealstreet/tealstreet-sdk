import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook, EnforcedRiskEntryStopReplacement, EnforcedRiskWorkingEntry } from './enforcedRisk';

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
 * 3. its own fills, matched by order id, once the store position has absorbed all of them (`absorbFills`). A fill
 *    heard before the answer names its order is matched when the answer does (`acknowledgeSend`, TEAL-1150);
 * 4. a fresh venue read issued no earlier than `readAfter` showing its order absent or final, with the
 *    positions read issued after it already in the store (`applyVenueRead`);
 * 5. the trader's Clear (`clearReservation`).
 *
 * A market rider (`bracketStop: null`) whose fill the position does not hold blocks a flat side; rule 3, 4 or 5
 * releases it (round 17), and an ack or timeout only sets `readAfter`. The Clear's confirm, generation bump and
 * refusal while this device has an order working or a send in flight on the side are the host's (TEAL-469). A send
 * is in flight until resolved by an answer or a venue read issued no earlier than its `readAfter`; a timeout alone
 * resolves nothing. The reservation does not record answer against timeout, so the host tracks resolution.
 *
 * Every resting opening order no send holds reserves too (`reserveRestingEntries`), and every amend
 * of one reserves on top of its order's reservation (`reserveAmend`). Pure state: the host keeps it in
 * memory, so a reload drops it; the first gate after load reserves the resting orders again.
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

/** Where lots an order filled under terms it no longer holds may have filled, at their worst. */
export interface ReservationPriorFill {
  readonly price: number;
  readonly marketFilled: boolean;
}

/** An amend not yet answered. */
export interface ReservationPendingAmend {
  /** Its admission key, minted by the host and unique like a send id. */
  readonly amendId: string;
  /** The order's terms once it applies, at its worst. */
  readonly terms: ReservationTerms;
  /** The attached stop it sets, when it changes it (`ReservationAmend.bracketStop`). */
  readonly bracketStop?: number | null;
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
   * The stop sent attached to it (`PlaceOrderOpts.stopLoss`, its bracket), or a resting row's `stopLoss`.
   * Flat, every entry on its side prices no nearer than the farthest bracket among them and the planned stop;
   * omitted, no nearer than the farthest stop the side is known to have held. Open, the whole position prices no
   * nearer than every bracket. An amend that moves it keeps the farther of the two, and one that removes it sets
   * null (no stop), until the reservation leaves. Null when sent: it carries none (it rode an open position's stops).
   */
  readonly bracketStop?: number | null;
  /**
   * Every known bracket its answered amends left behind (the sent one included): the venue may still hold any of
   * them (an amend that was not accepted may not have applied). Open, the whole position prices no nearer than the
   * farthest, and the nearest may flatten the trade first; with `bracketStop` null or unknown these still count.
   */
  readonly knownBrackets?: readonly number[];
  /**
   * An answered amend removed a bracket nobody had read (`bracketStop` was unknown, now null): the order, had the
   * venue not applied it, or lots it filled before may still carry that bracket. Open, it prices at the record too.
   */
  readonly bracketUnread?: true;
  /** Last accepted order-scoped replacement, retained until a later explicit venue reading contradicts it. */
  readonly confirmedBracket?: { readonly stop: number; readonly readAfter: number };
  /**
   * The newest stop amend a newer amend's answer settled before its own answer came: an accepted, exact
   * order-scoped replacement answered for it later still resolves the bracket (TEAL-479). Dropped once a stop
   * amend is reserved after it or settled, a read shows none, or its own answer arrives.
   */
  readonly lateConfirmable?: { readonly amendId: string; readonly stop: number };
  /**
   * A one-way reduce-only order or close path that executes at once (`reserve: 'close'`): it opens nothing,
   * so the walk never prices it, but until its evidence releases it a later plain order on its side gets no
   * closing credit for what it may close. Unsized (`nativeSize` 0 or unreadable, a close with no quantity), it
   * takes the whole position's credit until rule 1, 4 or 5 releases it.
   */
  readonly closeOnly?: true;
  /**
   * Set when the send was answered or timed out: the earliest issue time of a venue read that can
   * release it, at least one venue round trip later. Absent until then. A timed-out send stays in flight until a
   * read issued no earlier than this resolves it.
   */
  readonly readAfter?: number;
  /**
   * It rests and none of its fills was heard since it was reserved, so an early journal (`openFillJournal`) no longer speaks for it: a move before its
   * first heard fill is not its own. Cleared by that fill.
   */
  readonly restsUnfilled?: true;
  /**
   * Set by the first fill of a send that rested, where another send still needs the leg's early journal: the position
   * its own fills are judged from. Null when it was not known; they then wait for a read.
   */
  readonly firstFillAt?: number | null;
  /** Native size of its own fills the store position has absorbed. */
  readonly absorbedNative: number;
  /** Reserved over an order that already existed: what its row showed filled then, native. */
  readonly filledBeforeReserved?: number;
  /**
   * Set while the position may not hold `filledBeforeReserved` yet (the row can run ahead of it): that
   * size counts as unheard fills until a venue read issued no earlier than `readAfter` confirms it.
   */
  readonly filledUnconfirmed?: true;
  /**
   * Amends not yet answered, oldest first. While any is pending, the terms above are the newest one's at
   * the largest size any layer holds, each layer counts on its own, and no venue read can release it.
   */
  readonly pendingAmends?: readonly ReservationPendingAmend[];
  /** Present while amends are pending: the terms with none of them applied. */
  readonly settled?: ReservationTerms;
  /**
   * The worst fill among terms its order held before its settled ones: lots it filled then may be
   * unheard, so whatever its row does not show is priced no better than this.
   */
  readonly priorFill?: ReservationPriorFill;
  /**
   * Set while its newest settled amend was not definitively accepted (a timeout, or an answer that says
   * nothing): the order may still rest at the terms `priorFill` holds, so no venue read drops it.
   */
  readonly settledUnaccepted?: true;
  /**
   * Set with `settledUnaccepted`: where the walk reaches the older terms the order may still rest at (a
   * buy's lowest activation, a sell's highest; infinite when they all fill at once), so its settled terms
   * are walked no earlier than this.
   */
  readonly olderRest?: number;
}

export interface ReservationFill {
  /** The reservation it belongs to; absent for a fill of any other order on the trade. */
  readonly sendId?: string;
  /** A cleared send's fill: still counted as a filled lot on this side until the position holds it. */
  readonly clearedSide?: OrderSide;
  /** The venue's id of its order: an answer that names it later proves whose fill it is (TEAL-1150). */
  readonly orderId?: string;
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
  /**
   * Unowned fills a venue read proved the position holds while a send or amend was unanswered. They count
   * nowhere; they are kept only so an answer that names their order credits them to it.
   */
  readonly landedFills?: readonly ReservationFill[];
  /** Opened beside a send, before any fill (`openFillJournal`). */
  readonly early?: true;
}

export interface EnforcedRiskReservations {
  readonly sends: readonly EnforcedRiskReservation[];
  readonly journals: readonly ReservationFillJournal[];
}

export const NO_RESERVATIONS: EnforcedRiskReservations = { sends: [], journals: [] };

/**
 * Required host input: every loaded leg, including an absent/flat leg, is explicit (flat is 0).
 * Null or omitted means not loaded/unknown and cannot absorb fills or settle a venue read.
 */
export type ReservationLegPositions = Partial<Record<ReservationLeg, number | null>>;

/** A reservation the ledger refuses to write: the host must not send it as admitted. */
export class EnforcedRiskReservationError extends Error {
  constructor(
    readonly code: 'alreadyReserved' | 'hedgeCloser' | 'notReserved',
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

/** A reduce-only order or close with no readable size: it may close the whole position. */
const unsizedClose = (r: EnforcedRiskReservation) =>
  r.closeOnly === true && !(Number.isFinite(r.nativeSize) && r.nativeSize > 0);

/** Fills from before it was reserved that the position may not hold yet. */
const unconfirmedFilled = (r: EnforcedRiskReservation) => (r.filledUnconfirmed ? (r.filledBeforeReserved ?? 0) : 0);

/** What a held send may still fill that no heard fill explains. */
const unexplained = (state: EnforcedRiskReservations, r: EnforcedRiskReservation) =>
  r.nativeSize + unconfirmedFilled(r) - r.absorbedNative - sumAbs(ownFills(state, r.sendId));

/** Where a set of terms fills at its worst: a market trigger at the worse of its trigger and expected fill. */
const fillOf = (side: OrderSide, terms: ReservationTerms): ReservationPriorFill => ({
  price: terms.trigger !== undefined && terms.marketFilled ? worsePrice(side, terms.trigger, terms.price) : terms.price,
  marketFilled: terms.marketFilled,
});
/** A buy fills worse higher, a sell lower. */
const worsePrice = (side: OrderSide, a: number, b: number) =>
  side === OrderSide.Buy ? Math.max(a, b) : Math.min(a, b);
/**
 * The bracket an entry may carry after an amend sets `next`: the farther of the two (a buy's lower, a sell's
 * higher), null (none) once any amend may have removed it, and unknown while the old one is.
 */
const widerBracket = (side: OrderSide, current: number | null | undefined, next: number | null | undefined) => {
  if (current === null || next === null) return null;
  // an unknown bracket stays unknown: the farther of it and the new one is no nearer than the side's record
  if (!validPrice(current) || !validPrice(next)) return current;
  return side === OrderSide.Buy ? Math.min(current, next) : Math.max(current, next);
};
/** A removal over a bracket nobody read leaves it possible: null alone would read as carrying none. */
const bracketUnreadOf = (holder: EnforcedRiskReservation, stop: number | null | undefined) =>
  holder.bracketUnread === true || (stop === null && holder.bracketStop !== null && !validPrice(holder.bracketStop));
/** The readable brackets among those given, each once. */
const knownBracketsOf = (brackets: readonly (number | null | undefined)[]) => [
  ...new Set(brackets.filter((stop): stop is number => stop !== null && validPrice(stop))),
];
const worseFill = (
  side: OrderSide,
  a: ReservationPriorFill | undefined,
  b: ReservationPriorFill,
): ReservationPriorFill =>
  a ? { price: worsePrice(side, a.price, b.price), marketFilled: a.marketFilled || b.marketFilled } : b;

/**
 * Where the walk reaches a set of terms resting on the loss side: a trigger's activation (and a limit beyond
 * it), or a limit. A market fill with no trigger is at once: infinitely early.
 */
const restOf = (side: OrderSide, terms: ReservationTerms) => {
  const buy = side === OrderSide.Buy;
  if (terms.trigger === undefined) return terms.marketFilled ? (buy ? Infinity : -Infinity) : terms.price;
  if (terms.marketFilled) return terms.trigger;
  return buy ? Math.min(terms.trigger, terms.price) : Math.max(terms.trigger, terms.price);
};
/** The later of two places on the walk: a buy's lower, a sell's higher. */
const laterRest = (side: OrderSide, a: number | undefined, b: number) =>
  a === undefined ? b : side === OrderSide.Buy ? Math.min(a, b) : Math.max(a, b);

/** `a` fills no worse than `b`: no worse a price, and buffered only if `b` is. */
const noWorse = (side: OrderSide, a: ReservationPriorFill, b: ReservationPriorFill) =>
  worsePrice(side, a.price, b.price) === b.price && (!a.marketFilled || b.marketFilled);

/**
 * A layer's terms for lots it cannot attribute to its row: walked at its own terms, trigger included, since
 * its order may still rest there. Lots filled under older terms may be among them at a worse price, so then
 * it pays no better than that fill (`worstFill`).
 */
const pricedAt = (side: OrderSide, layer: ReservationTerms, prior: ReservationPriorFill | undefined) => ({
  price: layer.price,
  marketFilled: layer.marketFilled,
  ...(layer.trigger === undefined ? {} : { trigger: layer.trigger }),
  ...(prior && !noWorse(side, prior, fillOf(side, layer)) ? { worstFill: prior } : {}),
});

const termsOf = ({ price, nativeSize, marketFilled, trigger, amended }: ReservationTerms): ReservationTerms => ({
  price,
  nativeSize,
  marketFilled,
  ...(trigger === undefined ? {} : { trigger }),
  ...(amended ? { amended } : {}),
});

const idTaken = (state: EnforcedRiskReservations, id: string) =>
  state.sends.some(
    (r) => r.sendId === id || r.pendingAmends?.some((a) => a.amendId === id) || r.lateConfirmable?.amendId === id,
  );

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

/** The terms its order holds with no pending amend applied. */
const settledTerms = (r: EnforcedRiskReservation): ReservationTerms =>
  r.pendingAmends && r.settled ? r.settled : termsOf(r);

/** Every set of terms its order may rest at, oldest first: the settled ones, then each pending amend's. */
const layersOf = (r: EnforcedRiskReservation): readonly ReservationTerms[] =>
  r.pendingAmends ? [settledTerms(r), ...r.pendingAmends.map((a) => a.terms)] : [termsOf(r)];

/** The worst fill among every set of terms its order may have rested at. */
const worstFillOf = (r: EnforcedRiskReservation) =>
  layersOf(r).reduce<ReservationPriorFill | undefined>(
    (worst, layer) => worseFill(r.side, worst, fillOf(r.side, layer)),
    r.priorFill,
  );

/**
 * Sets a reservation's terms from its settled terms and pending amends: the newest amend's, at the
 * largest size any of them holds.
 */
const withTerms = (
  r: EnforcedRiskReservation,
  settled: ReservationTerms,
  pending: readonly ReservationPendingAmend[],
): EnforcedRiskReservation => {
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
  if (pending.length === 0) return { ...rest, ...termsOf(settled) };
  const nativeSize = Math.max(settled.nativeSize, ...pending.map((a) => a.terms.nativeSize));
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
  const journals = state.journals.filter((journal) => {
    if (journal.fills.length > 0 || journal.baseline === null) return true;
    const held = state.sends.filter(onLeg(journal));
    // an early journal goes once every send left on its leg rests unfilled: the next fill starts one
    return held.length > 0 && !(journal.early && held.every((r) => r.restsUnfilled));
  });
  return journals.length === state.journals.length ? state : { ...state, journals };
};

/** Fully filled and every fill absorbed: the position now counts all of it. */
const releaseAbsorbed = (state: EnforcedRiskReservations): EnforcedRiskReservations => {
  const done = state.sends.filter(
    (r) =>
      ownFills(state, r.sendId).length === 0 &&
      // an unsized close may still be closing: only rule 1, 4 or 5 releases it
      r.nativeSize > 0 &&
      r.absorbedNative > 0 &&
      r.nativeSize - r.absorbedNative <= noise(r.nativeSize) &&
      !r.pendingAmends &&
      !r.filledUnconfirmed,
  );
  return withoutSends(state, new Set(done.map((r) => r.sendId)));
};

export type NewReservation = Omit<
  EnforcedRiskReservation,
  | 'venueOrderIds'
  | 'absorbedNative'
  | 'readAfter'
  | 'pendingAmends'
  | 'settled'
  | 'amended'
  | 'filledBeforeReserved'
  | 'filledUnconfirmed'
  | 'priorFill'
  | 'settledUnaccepted'
  | 'olderRest'
  | 'lateConfirmable'
> & { readonly venueOrderIds?: readonly string[] };

/**
 * Admission: call in the same synchronous step as the `enforceOpeningRisk` that admitted the send,
 * with no await between, so a second send never reads the budget without it. One per part the outcome
 * lists and, within a part, one per scaled leg, each with its own id, size and terms: one set of terms
 * cannot carry a ladder's prices. Only openings reserve: in hedge mode an opening send that closes its leg
 * throws (`hedgeCloser`), because its fills would move a leg the ledger reads as untouched. A `closeOnly`
 * one never throws: it opens nothing, and a throw would block the close.
 */
export const reserveSend = (state: EnforcedRiskReservations, send: NewReservation): EnforcedRiskReservations => {
  if (idTaken(state, send.sendId)) {
    throw new EnforcedRiskReservationError('alreadyReserved', `enforced risk: send ${send.sendId} is already reserved`);
  }
  // a reduce-only close opens nothing, so whatever leg it names it never blocks the close (R3)
  if (!send.closeOnly) assertOpening(send.sendId, send.side, send.leg);
  return {
    ...state,
    sends: [...state.sends, { ...send, venueOrderIds: send.venueOrderIds ?? [], absorbedNative: 0 }],
  };
};

export interface ReservationBaseline {
  readonly account: string;
  readonly symbol: string;
  readonly leg: ReservationLeg;
  /** The store's leg position as the send is reserved; null when it is not known. */
  readonly position: number | null;
  readonly at: number;
}

/**
 * Starts a send's leg journal from the position it was reserved at, in the same synchronous step as its
 * `reserveSend`: a frame that beats its fill event then reads as a move the fill explains, not as the position
 * before it (TEAL-1150). A leg already journaled keeps its older baseline, and an unknown position starts none,
 * so the first fill does. Until a heard fill of its own proves the move, the move and the send both count.
 *
 * **It is for the seconds an order that fills at once is in flight.** A send that rests unfilled leaves it
 * (`restingUnfilled`): over the hours an order rests, another order's move could pass for its fill.
 *
 * Accepted edge (lead decision, 2026-12-24), only for an order that fills at once: the proof rests on the ledger's
 * premise that an order no reservation holds is heard filling before its frame. Broken by a move of a matching size,
 * our heard fill reads as in the position and the count is LOW by it, until our own frame or the other order's fill
 * comes. A host moves no resting stop farther until something proves the position holds our fill, however long that takes
 * (web: `countMayBeLow`; box resident: `count_may_be_low`); time alone proves nothing.
 */
export const openFillJournal = (
  state: EnforcedRiskReservations,
  { account, symbol, leg, position, at }: ReservationBaseline,
): EnforcedRiskReservations =>
  !knownPosition(position) || state.journals.some(onLeg({ account, symbol, leg }))
    ? state
    : {
        ...state,
        journals: [
          ...state.journals,
          { account, symbol, leg, baseline: position, baselineAt: at, fills: [], early: true },
        ],
      };

/** Only a market order with no trigger is over once sent: any other may rest, a marketable limit's rest included. */
const fillsAtOnce = (r: ReservationTerms) => r.marketFilled && r.trigger === undefined;

/**
 * The send at `sendId` was answered, or a row shows it, and nothing says it filled. Unless it fills at once or one of
 * its fills was heard, it is taken as resting: its fills are then judged from its first one, as if no journal had been
 * opened for it. A frame that beats that fill counts twice until a read: too near, never past the max loss.
 */
const restingUnfilled = (state: EnforcedRiskReservations, sendId: string): EnforcedRiskReservations => {
  const r = state.sends.find((send) => send.sendId === sendId);
  if (!r || r.restsUnfilled || r.firstFillAt !== undefined || fillsAtOnce(settledTerms(r))) return state;
  if (r.absorbedNative > 0 || ownFills(state, sendId).length > 0) return state;
  return dropSettledJournals(replaceSend(state, r, { ...r, restsUnfilled: true }));
};

/** An answer still to come may name an order whose fills were already heard. */
const awaitsAnswer = (r: EnforcedRiskReservation) => r.readAfter === undefined || r.pendingAmends !== undefined;

const withoutStaleLanded = (state: EnforcedRiskReservations): EnforcedRiskReservations =>
  state.journals.some((j) => j.landedFills && !state.sends.some((r) => onLeg(j)(r) && awaitsAnswer(r)))
    ? {
        ...state,
        journals: state.journals.map((journal) => {
          if (state.sends.some((r) => onLeg(journal)(r) && awaitsAnswer(r))) return journal;
          const { landedFills: _landed, ...rest } = journal;
          return rest;
        }),
      }
    : state;

/**
 * Binds venue ids to a send and claims the fills heard under them before it held them (TEAL-1150). Only an exact
 * venue id on its own leg and side proves a fill is its own. Size, price and timing never do: a wrong claim would
 * count an order less than once and put the stop past the max loss, where an unclaimed fill only puts it nearer.
 */
const learnVenueIds = (
  state: EnforcedRiskReservations,
  r: EnforcedRiskReservation,
  ids: readonly string[],
): EnforcedRiskReservations => {
  const learned = new Set(ids.filter((id) => !r.venueOrderIds.includes(id)));
  if (learned.size === 0) return state;
  const isOwn = (fill: ReservationFill) =>
    fill.sendId === undefined &&
    fill.orderId !== undefined &&
    learned.has(fill.orderId) &&
    sideOfMove(r.leg, fill.signedNative) === r.side;
  const claim = (fill: ReservationFill): ReservationFill => {
    if (!isOwn(fill)) return fill;
    const { clearedSide: _side, ...rest } = fill;
    return { ...rest, sendId: r.sendId };
  };
  let landed = 0;
  const journals = state.journals.map((journal) => {
    if (!onLeg(r)(journal)) return journal;
    const claimed = { ...journal, fills: journal.fills.map(claim) };
    if (!journal.landedFills) return claimed;
    landed += sumAbs(journal.landedFills.filter(isOwn));
    return { ...claimed, landedFills: journal.landedFills.filter((fill) => !isOwn(fill)) };
  });
  const bound = { ...r, venueOrderIds: union(r.venueOrderIds, ids), absorbedNative: r.absorbedNative + landed };
  return replaceSend({ ...state, journals }, r, bound);
};

const amendHolder = (state: EnforcedRiskReservations, amendId: string) =>
  state.sends.find((r) => r.pendingAmends?.some((a) => a.amendId === amendId));

export interface ReservationAck {
  /** Venue order ids the answer carried, in the venue's exact format. */
  readonly venueOrderIds?: readonly string[];
  readonly readAfter: number;
  /** An amend the venue definitively accepted; absent when it timed out or the answer says nothing. */
  readonly accepted?: boolean;
  /** Exact bracket terms confirmed by the accepted amend, with proven scope and replacement semantics. */
  readonly confirmedBracket?: EnforcedRiskEntryStopReplacement & { readonly stop: number };
}

/**
 * A send or an amend was answered or timed out: bind its venue ids and the earliest read that can
 * release it. An amend's answer settles it and every older one, since the venue applies an order's
 * amends in the order sent. Accepted, its terms are the order's; otherwise it may not have applied,
 * so the size stays the largest any of them held and the order may still rest at the older terms
 * (`settledUnaccepted`). Either way the order may have filled unheard under the terms it held before:
 * their worst fill stays in `priorFill`. Its fills heard before the answer named its order become its own; the
 * host then runs `absorbFills` on the store's positions, since no later frame need come to release them.
 */
export const acknowledgeSend = (
  state: EnforcedRiskReservations,
  id: string,
  ack: ReservationAck,
): EnforcedRiskReservations => {
  const answering =
    amendHolder(state, id) ??
    state.sends.find((r) => r.sendId === id) ??
    state.sends.find((r) => r.lateConfirmable?.amendId === id);
  if (!answering) return state;
  const learned = learnVenueIds(state, answering, ack.venueOrderIds ?? []);
  const settled = restingUnfilled(withoutStaleLanded(settleAnswer(learned, id, ack)), answering.sendId);
  const credited =
    learned.sends.find((r) => r.sendId === answering.sendId)?.absorbedNative !== answering.absorbedNative;
  return credited ? releaseAbsorbed(settled) : settled;
};

const settleAnswer = (state: EnforcedRiskReservations, id: string, ack: ReservationAck): EnforcedRiskReservations => {
  const holder = amendHolder(state, id) ?? state.sends.find((r) => r.sendId === id);
  if (!holder) {
    const late = state.sends.find((r) => r.lateConfirmable?.amendId === id);
    return late ? replaceSend(state, late, confirmLate(late, ack)) : state;
  }
  const answered = {
    ...holder,
    venueOrderIds: union(holder.venueOrderIds, ack.venueOrderIds ?? []),
    readAfter: Math.max(holder.readAfter ?? -Infinity, ack.readAfter),
  };
  const pending = holder.pendingAmends ?? [];
  const at = pending.findIndex((a) => a.amendId === id);
  if (at < 0) return replaceSend(state, holder, answered);
  const before = settledTerms(holder);
  const folded = [
    ...(ack.accepted ? [] : [before.nativeSize]),
    ...pending.slice(0, at + 1).map((a) => a.terms.nativeSize),
  ];
  const settled = {
    ...pending[at].terms,
    nativeSize: ack.accepted ? pending[at].terms.nativeSize : Math.max(...folded),
  };
  const priorFill = [before, ...pending.slice(0, at).map((a) => a.terms)].reduce<ReservationPriorFill | undefined>(
    (worst, terms) => worseFill(holder.side, worst, fillOf(holder.side, terms)),
    holder.priorFill,
  );
  const { settledUnaccepted: _u, olderRest: _o, ...rest } = answered;
  // not accepted, the order may still rest at any terms since the last accepted answer
  const olderRest = [before, ...pending.slice(0, at).map((a) => a.terms)].reduce<number | undefined>(
    (later, terms) => laterRest(holder.side, later, restOf(holder.side, terms)),
    holder.settledUnaccepted ? holder.olderRest : undefined,
  );
  const applied = ack.accepted
    ? rest
    : { ...rest, settledUnaccepted: true as const, ...(olderRest === undefined ? {} : { olderRest }) };
  // a bracket an answered amend set stays beside the older one: lots it filled before may still carry that
  const resolvesUnknown =
    !validPrice(holder.bracketStop ?? undefined) || holder.bracketUnread || holder.confirmedBracket !== undefined;
  const confirmedStop =
    resolvesUnknown &&
    ack.accepted === true &&
    ack.confirmedBracket?.scope === 'order' &&
    ack.confirmedBracket.replacesPrevious === true &&
    validPrice(ack.confirmedBracket.stop) &&
    ack.confirmedBracket.stop === pending[at].bracketStop
      ? ack.confirmedBracket.stop
      : undefined;
  const knownBrackets = knownBracketsOf([
    ...(holder.knownBrackets ?? []),
    holder.bracketStop,
    ...pending.slice(0, at + 1).map((a) => a.bracketStop),
  ]);
  // the newest stop amend settled here: answered later, its own accepted confirmation still counts
  const lastStopAmend = pending
    .slice(0, at + 1)
    .reduce<number>((last, a, i) => (a.bracketStop === undefined ? last : i), -1);
  const stopAmend = pending[lastStopAmend];
  const lateConfirmable =
    confirmedStop !== undefined
      ? undefined
      : lastStopAmend < 0
        ? holder.lateConfirmable
        : lastStopAmend < at && resolvesUnknown && validPrice(stopAmend.bracketStop ?? undefined)
          ? { amendId: stopAmend.amendId, stop: stopAmend.bracketStop as number }
          : undefined;
  const bracketStop =
    confirmedStop !== undefined
      ? farthestOf(holder.side, knownBrackets, confirmedStop)
      : pending
          .slice(0, at + 1)
          .reduce<number | null | undefined>(
            (wide, a) => widerBracket(holder.side, wide, a.bracketStop),
            holder.bracketStop,
          );
  const { bracketUnread: _unread, lateConfirmable: _late, ...readable } = applied;
  const { lateConfirmable: _held, ...unconfirmed } = applied;
  const bracketed = {
    ...(confirmedStop === undefined ? unconfirmed : readable),
    ...(lateConfirmable === undefined ? {} : { lateConfirmable }),
    ...(bracketStop === undefined ? {} : { bracketStop }),
    ...(confirmedStop === undefined ? {} : { confirmedBracket: { stop: confirmedStop, readAfter: ack.readAfter } }),
    ...(knownBrackets.length > 0 ? { knownBrackets } : {}),
    ...(confirmedStop === undefined && bracketUnreadOf(holder, bracketStop) ? { bracketUnread: true as const } : {}),
  };
  return replaceSend(state, holder, withTerms({ ...bracketed, priorFill }, settled, pending.slice(at + 1)));
};

const farthestOf = (side: OrderSide, brackets: readonly number[], from: number) =>
  brackets.reduce((far, stop) => (side === OrderSide.Buy ? Math.min(far, stop) : Math.max(far, stop)), from);

/**
 * The answer of a stop amend a newer amend's answer already settled. Only an accepted, exact, order-scoped
 * replacement resolves its unknown bracket, keeping every older known one; any answer is its last.
 */
const confirmLate = (holder: EnforcedRiskReservation, ack: ReservationAck): EnforcedRiskReservation => {
  const { lateConfirmable, ...rest } = holder;
  const answered = {
    ...rest,
    venueOrderIds: union(holder.venueOrderIds, ack.venueOrderIds ?? []),
    readAfter: Math.max(holder.readAfter ?? -Infinity, ack.readAfter),
  };
  const confirmed = ack.confirmedBracket;
  const unresolved =
    !validPrice(holder.bracketStop ?? undefined) || holder.bracketUnread || holder.confirmedBracket !== undefined;
  if (
    !lateConfirmable ||
    !unresolved ||
    ack.accepted !== true ||
    confirmed?.scope !== 'order' ||
    confirmed.replacesPrevious !== true ||
    !validPrice(confirmed.stop) ||
    confirmed.stop !== lateConfirmable.stop
  ) {
    return answered;
  }
  const knownBrackets = knownBracketsOf([...(holder.knownBrackets ?? []), holder.bracketStop, confirmed.stop]);
  const { bracketUnread: _unread, ...readable } = answered;
  return {
    ...readable,
    bracketStop: farthestOf(holder.side, knownBrackets, confirmed.stop),
    confirmedBracket: { stop: confirmed.stop, readAfter: ack.readAfter },
    knownBrackets,
  };
};

/**
 * Rule 1: nothing reached the venue. A refused amend reverts only itself, never the send or the
 * resting reservation under it, which may have filled unheard. A send whose own fills were heard did
 * reach the venue: only rule 3, 4 or 5 releases it then.
 */
export const releaseNotSent = (state: EnforcedRiskReservations, id: string): EnforcedRiskReservations => {
  const holder = amendHolder(state, id);
  if (holder) {
    const pending = (holder.pendingAmends ?? []).filter((a) => a.amendId !== id);
    return replaceSend(state, holder, withTerms(holder, settledTerms(holder), pending));
  }
  const late = state.sends.find((o) => o.lateConfirmable?.amendId === id);
  if (late) {
    // refused, the late answer can no longer confirm it
    const { lateConfirmable: _late, ...refused } = late;
    return replaceSend(state, late, refused);
  }
  const r = state.sends.find((o) => o.sendId === id);
  if (!r || r.absorbedNative > 0 || ownFills(state, id).length > 0) return state;
  return withoutSends(state, new Set([id]));
};

const mayHaveFilledUnheard = (state: EnforcedRiskReservations, r: EnforcedRiskReservation) =>
  unsizedClose(r) || unexplained(state, r) > noise(r.nativeSize);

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
 * hold yet keep counting. If it may have filled unheard, what no heard fill explains keeps counting as a
 * filled lot at its worst terms, its leg absorbs nothing until a read issued no earlier than `at`
 * resyncs it, and the leg's unowned fills that move its side count too: a fill heard before its ids
 * were bound is one of them.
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
  // heard at `at`, so the read that resyncs the leg finds it in its positions and drops it
  const unheard: ReservationFill = {
    clearedSide: r.side,
    signedNative: signedMove(r.leg, r.side, unexplained(state, r)),
    price: (worstFillOf(r) ?? fillOf(r.side, r)).price,
    heardAt: at,
  };
  const blind = blindLeg(
    { ...cleared, journals: cleared.journals.map((j) => (ours(j) ? { ...j, fills: j.fills.map(counted) } : j)) },
    r,
    at,
  );
  // an unsized close's unheard fills have no size to count: the blind leg absorbs nothing until the read
  if (unsizedClose(r)) return blind;
  return {
    ...blind,
    journals: blind.journals.map((j) => (ours(j) ? { ...j, fills: [...j.fills, unheard] } : j)),
  };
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
  /**
   * The order's full remaining after the amend, at its worst, from the same row. Amends send a new total
   * quantity; where the venue's amend or replace sets a new remaining instead, this includes what the old
   * order can still fill before the replace lands. Host premise: the venue refuses an amend whose new total
   * is below what the order has filled (answer it `accepted: false` or `releaseNotSent`, never accepted);
   * where it accepts one, fills the row does not show yet are undercounted.
   */
  readonly nativeRemaining: number;
  /**
   * The order's attached stop once the amend applies, when the amend changes it: its price, or null when the
   * amend removes it. Omitted, unchanged. Until its reservation leaves, the order prices at the farther of the
   * old and new brackets, and with null it has no stop (flat, every opening on its side refuses).
   */
  readonly bracketStop?: number | null;
}

/**
 * Any amend of a resting opening order, risk-adding or risk-lowering, reserved like a send: on a
 * cancel-and-replace venue the old row can leave before the replacement shows. Each amend is held on
 * its own, at the order's full new worst case, and its row covers it only once it shows the new terms.
 * It lands on its order's reservation, whose terms stay as the settled layer, so a refusal or an
 * amend that applies after the order filled at its old terms still counts those. An order no
 * reservation holds throws `notReserved`: run `reserveRestingEntries` on the current book first.
 * Settle it under its `amendId` with `acknowledgeSend` or `releaseNotSent`.
 */
export const reserveAmend = (before: EnforcedRiskReservations, amend: ReservationAmend): EnforcedRiskReservations => {
  const {
    amendId,
    venueOrderId,
    clientOrderId,
    account,
    symbol,
    side,
    leg,
    nativeFilled,
    nativeRemaining,
    bracketStop,
    ...terms
  } = amend;
  if (idTaken(before, amendId)) {
    throw new EnforcedRiskReservationError('alreadyReserved', `enforced risk: amend ${amendId} is already reserved`);
  }
  assertOpening(amendId, side, leg);
  const isHeld = (r: EnforcedRiskReservation) =>
    onLeg({ account, symbol, leg })(r) && r.side === side && isOrderOf(r, { id: venueOrderId, clientOrderId });
  const unbound = before.sends.find(isHeld);
  // a row can name its order before the answer does: fills heard under that id are its own from here
  const state = unbound ? learnVenueIds(before, unbound, [venueOrderId]) : before;
  const held = state.sends.find(isHeld);
  if (held) {
    // since it was reserved, its order has filled at least what the row shows and what was heard
    const heard = held.absorbedNative + sumAbs(ownFills(state, held.sendId));
    // once confirmed, its size counts what the row showed filled before it was reserved
    const shown = validSize(nativeFilled) ? Math.max(0, nativeFilled - unconfirmedFilled(held)) : held.nativeSize;
    const nativeSize = Math.max(heard, shown) + nativeRemaining;
    const pending = [
      ...(held.pendingAmends ?? []),
      {
        amendId,
        terms: { ...termsOf({ ...terms, nativeSize }), amended: true as const },
        ...(bracketStop === undefined ? {} : { bracketStop }),
      },
    ];
    // a later stop amend may move the stop the late answer would confirm
    const { lateConfirmable: _late, ...unmoved } = held;
    const bound = {
      ...(bracketStop === undefined ? held : unmoved),
      venueOrderIds: union(held.venueOrderIds, [venueOrderId]),
      clientIds: union(held.clientIds, [clientOrderId]),
    };
    const amended = replaceSend(state, held, withTerms(bound, settledTerms(held), pending));
    return shown > 0 ? amended : restingUnfilled(amended, held.sendId);
  }
  throw new EnforcedRiskReservationError(
    'notReserved',
    `enforced risk: amend ${amendId} is of an order no reservation holds; reserve its resting row first`,
  );
};

/** The id `reserveRestingEntries` gives a resting order's reservation. */
export const restingSendId = (account: string, symbol: string, venueOrderId: string) =>
  `resting:${JSON.stringify([account, symbol, venueOrderId])}`;

/**
 * Reserves each resting opening order on the trade that no reservation holds: one placed with the mode
 * off, before a reload, or from another device. Its row can leave the store before the position holds
 * its fills, and it would then count nowhere. Call it at every gate before the book is read, the
 * first after load and an amend's included, so an order placed elsewhere is reserved at the first gate
 * that sees its row. `at` is when the rows were read: a venue read issued no earlier can release it. It is released only by its own evidence, as a
 * send is. What its row shows filled may not be in the position yet, so it counts as unheard fills
 * until a read issued no earlier than `at` confirms it. This app's Creating placeholders are skipped:
 * their sends hold them.
 */
export const reserveRestingEntries = (
  state: EnforcedRiskReservations,
  book: Pick<EnforcedRiskBook, 'orders' | 'nativeRemaining' | 'legOf' | 'referencePrice'>,
  account: string,
  symbol: string,
  options: { readonly at: number; readonly hedged: boolean },
): EnforcedRiskReservations => {
  const ours = onTrade(account, symbol);
  let next = state;
  for (const order of book.orders) {
    if (order.status === OrderStatus.Creating || !isWorkingOpeningOrder(order, order.side, book.legOf)) continue;
    // scoped by trade: another account or symbol can carry the same venue id
    const sendId = restingSendId(account, symbol, order.id);
    const holder = next.sends.find((r) => ours(r) && isOrderOf(r, order));
    if (holder && !(order.filled > 0)) next = restingUnfilled(next, holder.sendId);
    if (holder || idTaken(next, sendId)) continue;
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
          ...(validPrice(order.stopLoss) ? { bracketStop: order.stopLoss } : {}),
          readAfter: options.at,
          absorbedNative: 0,
          filledBeforeReserved: filled,
          ...(filled > 0 ? { filledUnconfirmed: true as const } : {}),
        },
      ],
    };
    next = restingUnfilled(next, sendId);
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
    ...(event.orderId === undefined ? {} : { orderId: event.orderId }),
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
    ...(journal?.landedFills ? { landedFills: journal.landedFills } : {}),
    ...(journal?.early ? { early: true as const } : {}),
  };
  const first = owner?.restsUnfilled && readable ? withFirstFill(owner, journal, positionBefore) : undefined;
  return {
    sends: first ? state.sends.map((r) => (r === owner ? first : r)) : state.sends,
    journals: journal ? state.journals.map((j) => (j === journal ? next : j)) : [...state.journals, next],
  };
};

/** A resting send's first fill: beside an early journal it keeps its own start, else the journal's is this fill. */
const withFirstFill = (
  { restsUnfilled: _r, ...r }: EnforcedRiskReservation,
  journal: ReservationFillJournal | undefined,
  positionBefore: number | null,
): EnforcedRiskReservation =>
  journal?.early ? { ...r, firstFillAt: knownPosition(positionBefore) ? positionBefore : null } : r;

/** Beyond this many fills in one journal, subsets are not enumerated: only a whole side's fills are proven. */
const MAX_JOURNAL_FILLS = 14;

/**
 * `certainlyAbsorbed` for a journal too long to enumerate, such as a market order filled in many parts. If every
 * fill one way explains the move, one is certain when all the others and every unheard fill together fall short.
 */
const certainlyAbsorbedInFull = (
  fills: readonly ReservationFill[],
  moved: number,
  unheard: { readonly min: number; readonly max: number },
  tolerance: number,
): Set<number> => {
  const absorbed = new Set<number>();
  for (const way of [1, -1]) {
    const total = fills.reduce((sum, fill) => sum + Math.max(0, way * fill.signedNative), 0);
    const [least, most] = way > 0 ? [unheard.min, unheard.max] : [-unheard.max, -unheard.min];
    const rest = way * moved - total;
    if (rest < least - tolerance || rest > most + tolerance) continue;
    fills.forEach((fill, i) => {
      const size = way * fill.signedNative;
      if (size > 0 && total - size + most < way * moved - tolerance) absorbed.add(i);
    });
  }
  return absorbed;
};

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
  if (n === 0) return new Set();
  const tolerance = noise(scale);
  if (n > MAX_JOURNAL_FILLS) return certainlyAbsorbedInFull(fills, moved, unheard, tolerance);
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

/**
 * How far held sends' unheard fills could have moved a leg: a reserved send only opens its own leg, and an
 * unsized close may have closed all of it, so any move its way may be that close's alone.
 */
const unheardRange = (
  state: EnforcedRiskReservations,
  held: readonly EnforcedRiskReservation[],
  leg: ReservationLeg,
) => {
  let min = 0;
  let max = 0;
  for (const r of held) {
    if (r.leg !== leg) continue;
    const move = signedMove(leg, r.side, unsizedClose(r) ? Infinity : Math.max(0, unexplained(state, r)));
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
  const starts = new Map<string, number>();
  let changed = false;
  const journals = state.journals.map((journal) => {
    const now = positions[journal.leg];
    if (!ours(journal) || journal.baseline === null || !knownPosition(now)) return journal;
    const scale = Math.abs(now) + Math.abs(journal.baseline) + sumAbs(journal.fills);
    const unheard = unheardRange(state, held, journal.leg);
    const rested = new Map(held.filter((r) => onLeg(journal)(r)).map((r) => [r.sendId, r.firstFillAt]));
    const startOf = (fill: ReservationFill) => (fill.sendId === undefined ? undefined : rested.get(fill.sendId));
    const absorbed = certainlyAbsorbed(journal.fills, now - journal.baseline, unheard, scale);
    for (const [i, fill] of journal.fills.entries()) if (startOf(fill) !== undefined) absorbed.delete(i);
    // a send that rested is judged on the move since its own first fill, never on one from before it
    for (const [sendId, start] of rested) {
      if (!knownPosition(start) || !journal.fills.some((fill) => fill.sendId === sendId)) continue;
      for (const i of certainlyAbsorbed(journal.fills, now - start, unheard, scale))
        if (journal.fills[i].sendId === sendId) absorbed.add(i);
    }
    if (absorbed.size === 0) return journal;
    changed = true;
    for (const [sendId, start] of rested) {
      if (!knownPosition(start)) continue;
      // what was already in the position at its first fill is no part of the move since; unsure, it is taken as after
      const before = certainlyAbsorbed(journal.fills, start - journal.baseline, unheard, scale);
      const after = journal.fills.filter((fill, i) => absorbed.has(i) && (fill.sendId === sendId || !before.has(i)));
      starts.set(sendId, start + after.reduce((sum, fill) => sum + fill.signedNative, 0));
    }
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
    const start = starts.get(r.sendId);
    if (size === undefined && start === undefined) return r;
    return {
      ...r,
      absorbedNative: r.absorbedNative + (size ?? 0),
      ...(start === undefined ? {} : { firstFillAt: start }),
    };
  });
  return releaseAbsorbed(dropSettledJournals({ sends, journals }));
};

export interface ReservationVenueRead {
  /** When the open-orders read was issued, on the host's clock. */
  readonly issuedAt: number;
  /** The venue's answer: its open orders (trigger and algo lists included), and any terminal ones a lookup returned. */
  readonly orders: readonly (Pick<Order, 'id' | 'status' | 'side'> &
    Partial<Pick<Order, 'clientOrderId' | 'reduceOnly' | 'close' | 'stopLoss'>>)[];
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
 * without (a timeout holding only its client id) only when no opening order (for a `closeOnly` send, no
 * reduce-only or close order) is open on its side at all. A read issued no earlier than a journal's `baselineAt` resyncs it: fills heard before the read
 * are in its positions. A send released while its leg's journal cannot resync, and that may have
 * filled unheard, blinds it. It also confirms a resting reservation's earlier fills: they are in its
 * positions, so only fills heard since may be among them. With no amend pending and the newest settled one
 * accepted, it drops `priorFill`: lots filled under terms the order no longer holds executed before the answer,
 * so its positions hold them. After an amend that was not accepted the order may still rest at those terms,
 * and the read carries no terms to tell, so `priorFill` stays until the order leaves, a later amend is accepted, or
 * the trader clears it.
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
          : !live.some((o) => o.side === r.side && Boolean(o.reduceOnly || o.close) === Boolean(r.closeOnly)),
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
    // the position holds these too, but whose they are waits for an answer still to come
    const unnamed = state.sends.some((r) => onLeg(journal)(r) && awaitsAnswer(r))
      ? journal.fills.filter(
          (fill) => fill.heardAt <= read.issuedAt && fill.sendId === undefined && fill.orderId !== undefined,
        )
      : [];
    const landedFills = [...(journal.landedFills ?? []), ...unnamed];
    return {
      ...journal,
      baseline: at,
      baselineAt: read.issuedAt,
      fills: journal.fills.filter((fill) => fill.heardAt > read.issuedAt),
      ...(landedFills.length > 0 ? { landedFills } : {}),
    };
  });
  const credited: EnforcedRiskReservations = {
    journals,
    sends: state.sends.map((r) => {
      const size = credit.get(r.sendId);
      const landed = size === undefined ? r : { ...r, absorbedNative: r.absorbedNative + size };
      // the leg starts over from this read, and so does a send with no fill heard after it
      if (r.firstFillAt === undefined || !ours(r) || !resynced.has(r.leg)) return landed;
      if (journals.some((journal) => journal.fills.some((fill) => fill.sendId === r.sendId))) return landed;
      const { firstFillAt: _start, ...rest } = landed;
      return rest;
    }),
  };
  const answered = (r: EnforcedRiskReservation) =>
    ours(r) && r.readAfter !== undefined && read.issuedAt >= r.readAfter && knownPosition(read.positions[r.leg]);
  // confirmed only where the leg's next move is read from these positions: a resynced or absent journal
  const sends = credited.sends.map((r) => {
    const contradicted =
      ours(r) &&
      r.confirmedBracket !== undefined &&
      read.issuedAt >= r.confirmedBracket.readAfter &&
      live.some((order) => isOrderOf(r, order) && Object.hasOwn(order, 'stopLoss') && !validPrice(order.stopLoss));
    const { bracketStop: _stop, confirmedBracket: _confirmed, lateConfirmable: _late, ...unread } = r;
    const { lateConfirmable: _seen, ...unconfirmable } = r;
    // any read showing the order with no stop outweighs a confirmation still to come
    const showsNoStop =
      ours(r) &&
      r.lateConfirmable !== undefined &&
      live.some((order) => isOrderOf(r, order) && Object.hasOwn(order, 'stopLoss') && !validPrice(order.stopLoss));
    const readBracket = contradicted ? { ...unread, bracketUnread: true as const } : showsNoStop ? unconfirmable : r;
    const confirmed =
      r.filledUnconfirmed && answered(r) && (resynced.has(r.leg) || !journals.some(onLeg(r)))
        ? confirmFilled(credited, readBracket)
        : readBracket;
    // lots filled under terms its order held before an accepted amend are in these positions now
    if (!confirmed.priorFill || confirmed.pendingAmends || confirmed.settledUnaccepted || !answered(confirmed)) {
      return confirmed;
    }
    const { priorFill: _p, ...rest } = confirmed;
    return rest;
  });
  let result: EnforcedRiskReservations = { sends, journals };
  // with no journal on the leg the next one starts from the store, which holds this read's positions
  for (const r of sends) {
    if (!gone.has(r.sendId) || resynced.has(r.leg) || !mayHaveFilledUnheard(result, r)) continue;
    if (result.journals.some(onLeg(r))) result = blindLeg(result, r, read.issuedAt);
  }
  return releaseAbsorbed(dropSettledJournals(withoutSends(result, gone)));
};

/**
 * The position holds what a resting reservation's row showed filled. Its heard fills may be those same
 * executions, so each layer keeps as many of them as it could have filled since, at most.
 */
const confirmFilled = (state: EnforcedRiskReservations, r: EnforcedRiskReservation): EnforcedRiskReservation => {
  const { filledUnconfirmed: _f, ...rest } = r;
  const keep = Math.min(r.filledBeforeReserved ?? 0, r.absorbedNative + sumAbs(ownFills(state, r.sendId)));
  const grow = (terms: ReservationTerms) => ({ ...terms, nativeSize: terms.nativeSize + keep });
  if (!r.pendingAmends) return { ...rest, nativeSize: r.nativeSize + keep };
  return withTerms(
    rest,
    grow(settledTerms(r)),
    r.pendingAmends.map((a) => ({ ...a, terms: grow(a.terms) })),
  );
};

/** A row shows amended terms once it carries their price (and trigger). */
const showsTerms = (terms: ReservationTerms, order: Order) => {
  const same = (a: number | undefined, b: number) => a !== undefined && near(a, b, Math.abs(b));
  if (terms.trigger === undefined) return same(order.price, terms.price);
  return (
    same(order.price, terms.trigger) && (terms.marketFilled || same(order.extra?.conditionalOrderPrice, terms.price))
  );
};

/**
 * A row covers terms it shows. With no amend pending, an unamended send's are covered whatever the row's
 * terms. While one is pending every layer needs its own terms shown: a row at the amend's terms (an
 * optimistic `Updating` one included) proves nothing about the old terms the venue may still hold.
 */
const covers = (terms: ReservationTerms, order: Order, amending: boolean) =>
  (!terms.amended && !amending) || showsTerms(terms, order);

/** Where a row's own terms fill: its limit, or a market or trigger row at its price, buffered. */
const rowFillOf = (order: Order): ReservationPriorFill => {
  if (order.type === OrderType.Limit) return { price: order.price, marketFilled: false };
  const limit = order.type === OrderType.Market ? undefined : order.extra?.conditionalOrderPrice;
  return validPrice(limit) ? { price: limit, marketFilled: false } : { price: order.price, marketFilled: true };
};

/**
 * The book the gate reads. Each held send counts once beside its own live row, and a row deduplicates
 * at most one reservation. Its heard fills not yet absorbed count as filled lots at their fill price.
 * Every set of terms its order may rest at (the settled terms, then each pending amend's) counts on its
 * own, less those fills and less its row where the row shows those terms. What is left of a layer may
 * include lots filled unheard under older terms, so it is walked at its own terms (trigger included) and
 * pays no worse a price than the worst of them; a row whose order rested at worse terms does the same. After
 * an amend that was not accepted the order may still rest at older terms, so its settled terms are walked no
 * earlier than they would be (`olderRest`). A
 * row showing none, such as the old terms during an amend, stays in the book at its own terms. A chase
 * or TWAP entry in `extraEntries` with the send's algo id deduplicates like a row. Each carries the
 * send's bracket, and its row gets it through `bracketStopOf`. A cleared send's fills, and every heard
 * fill no reservation holds that opens its side (an order placed elsewhere that filled before any gate
 * reserved it), count as filled lots until the position holds them.
 */
export const withReservations = (
  book: EnforcedRiskBook,
  state: EnforcedRiskReservations,
  account: string,
  symbol: string,
): EnforcedRiskBook => {
  const ours = onTrade(account, symbol);
  const held = state.sends.filter(ours);
  const unowned = state.journals.filter(ours).flatMap((journal) =>
    journal.fills.flatMap((fill) => {
      if (fill.sendId !== undefined) return [];
      if (fill.clearedSide !== undefined) return [{ ...fill, side: fill.clearedSide }];
      // a hedge-mode fill that shrinks its leg opens nothing; one-way, either direction may open
      const side = sideOfMove(journal.leg, fill.signedNative);
      return closesLeg(side, journal.leg) ? [] : [{ ...fill, side }];
    }),
  );
  if (held.length === 0 && unowned.length === 0) return book;
  const brackets = new Map<Order, number | null>();
  const known = new Map<Order, readonly number[]>();
  const unread = new Set<Order>();
  const worstFills = new Map<Order, ReservationPriorFill>();
  const usedRows = new Set<Order>();
  const usedEntries = new Set<EnforcedRiskWorkingEntry>();
  const entries: EnforcedRiskWorkingEntry[] = [];
  const reservations = new Map<EnforcedRiskWorkingEntry, { readonly sendId: string; readonly orderId?: string }>();
  for (const r of held) {
    const row = book.orders.find(
      (o) => !usedRows.has(o) && isWorkingOpeningOrder(o, r.side, book.legOf) && isOrderOf(r, o),
    );
    if (row) usedRows.add(row);
    // a pending amend may move or remove its stop: the farther of every bracket it may carry
    const stop = (r.pendingAmends ?? []).reduce<number | null | undefined>(
      (wide, a) => widerBracket(r.side, wide, a.bracketStop),
      r.bracketStop,
    );
    // every known bracket it may carry, whichever of its amends the venue applied
    const knownStops = knownBracketsOf([
      ...(r.knownBrackets ?? []),
      r.bracketStop,
      ...(r.pendingAmends ?? []).map((a) => a.bracketStop),
    ]);
    const bracketUnread = bracketUnreadOf(r, stop);
    const bracket = {
      ...(stop === null || validPrice(stop) ? { stop } : {}),
      ...(knownStops.length > 0 ? { knownStops } : {}),
      ...(bracketUnread ? { bracketUnread: true as const } : {}),
      ...(r.closeOnly ? { closeOnly: true as const } : {}),
    };
    if (row && bracket.stop !== undefined) brackets.set(row, bracket.stop);
    if (row && knownStops.length > 0) known.set(row, knownStops);
    if (row && bracketUnread) unread.add(row);
    if (row) {
      // a stale row's remaining may hold lots filled unheard under worse terms: it pays that until a read
      const worst = worstFillOf(r);
      if (worst && !noWorse(r.side, worst, rowFillOf(row))) worstFills.set(row, worst);
    }
    const rowRemaining = row ? book.nativeRemaining(row) : 0;
    const entry = (book.extraEntries ?? []).find(
      (e) => !usedEntries.has(e) && e.side === r.side && e.id !== undefined && r.clientIds.includes(e.id),
    );
    if (entry) usedEntries.add(entry);
    const entryRemaining = entry && validSize(entry.nativeSize) ? entry.nativeSize : 0;
    const fills = ownFills(state, r.sendId);
    for (const fill of fills) {
      const ownedFill: EnforcedRiskWorkingEntry = {
        side: r.side,
        price: validPrice(fill.price) ? fill.price : r.price,
        nativeSize: Math.abs(fill.signedNative),
        marketFilled: true,
        filled: true,
        ...bracket,
      };
      entries.push(ownedFill);
      reservations.set(ownedFill, { sendId: r.sendId, ...(row === undefined ? {} : { orderId: row.id }) });
    }
    // an unsized close may take the whole position: it consumes every closing credit on its side
    if (r.closeOnly && !(Number.isFinite(r.nativeSize) && r.nativeSize > 0)) {
      entries.push({ side: r.side, price: r.price, nativeSize: Infinity, marketFilled: true, closeOnly: true });
      continue;
    }
    const filled = r.absorbedNative + sumAbs(fills) - unconfirmedFilled(r);
    let prior = r.priorFill;
    // with an amend unanswered the venue holds one layer's terms: the row's, or without a row the first (TEAL-504)
    const shown = row ? layersOf(r).findIndex((layer) => covers(layer, row, true)) : entry ? -1 : 0;
    for (const [i, layer] of layersOf(r).entries()) {
      const covered =
        entryRemaining +
        (row && covers(layer, row, r.pendingAmends !== undefined) && validSize(rowRemaining) ? rowRemaining : 0);
      const pending = layer.nativeSize - filled - covered;
      if (pending > noise(layer.nativeSize)) {
        // the settled terms are the first layer: the order may still rest at older ones instead
        const olderRest = i === 0 && r.olderRest !== undefined ? { latestRest: r.olderRest } : {};
        const pendingLayer: EnforcedRiskWorkingEntry = {
          side: r.side,
          nativeSize: pending,
          ...pricedAt(r.side, layer, prior),
          ...olderRest,
          ...bracket,
          ...(r.pendingAmends && i !== shown ? { alternateTerms: true as const } : {}),
        };
        entries.push(pendingLayer);
        const orderId = row?.id ?? entry?.id;
        reservations.set(pendingLayer, { sendId: r.sendId, ...(orderId === undefined ? {} : { orderId }) });
      }
      prior = worseFill(r.side, prior, fillOf(r.side, layer));
    }
  }
  for (const fill of unowned) {
    entries.push({
      side: fill.side,
      price: fill.price,
      nativeSize: Math.abs(fill.signedNative),
      marketFilled: true,
      filled: true,
    });
  }
  const hostBracket = book.bracketStopOf;
  const hostKnown = book.knownStopsOf;
  const hostWorst = book.worstFillOf;
  const hostUnread = book.bracketUnreadOf;
  const hostReservation = book.reservationOf;
  return {
    ...book,
    extraEntries: [...(book.extraEntries ?? []), ...entries],
    ...(brackets.size > 0
      ? { bracketStopOf: (order: Order) => (brackets.has(order) ? brackets.get(order) : hostBracket?.(order)) }
      : {}),
    ...(known.size > 0 ? { knownStopsOf: (order: Order) => known.get(order) ?? hostKnown?.(order) } : {}),
    ...(unread.size > 0
      ? { bracketUnreadOf: (order: Order) => unread.has(order) || hostUnread?.(order) === true }
      : {}),
    ...(worstFills.size > 0 ? { worstFillOf: (order: Order) => worstFills.get(order) ?? hostWorst?.(order) } : {}),
    ...(reservations.size > 0
      ? {
          reservationOf: (entry: EnforcedRiskWorkingEntry) => reservations.get(entry) ?? hostReservation?.(entry),
        }
      : {}),
  };
};

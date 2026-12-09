import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook, EnforcedRiskWorkingEntry } from './enforcedRisk';

import { OrderSide, OrderStatus } from '@tealstreet/safe-cex/src/types';
import { isWorkingOpeningOrder } from './enforcedRisk';

/**
 * Every opening send the gate admits, reserved against the enforced-risk budget (design §4.4).
 * The host writes the reservation in the same synchronous step as the admitting check. A
 * reservation is released only on evidence tied to that send, never on a timer or on
 * unattributed position growth:
 *
 * 1. not sent: a throw before the send, or a definitive venue refusal (`releaseNotSent`);
 * 2. its own live row only deduplicates (`withReservations`): row and reservation count once, never
 *    both, and a row that fills, shrinks or leaves releases nothing;
 * 3. its own fills, matched by order id, once the store position has absorbed all of them (`absorbFills`);
 * 4. a fresh venue read issued no earlier than `readAfter` showing its order absent or final, with the
 *    positions read issued after it already in the store (`applyVenueRead`);
 * 5. the trader's Clear (`clearReservation`).
 *
 * Pure state: the host keeps it in memory, so a reload drops it and a placed order then shows anyway.
 */

/** The terms a reservation is priced at; the walk re-prices them at the current stops. */
export interface ReservationTerms {
  /** The assumed fill `F′`: the limit, or a market leg's expected fill. */
  readonly price: number;
  /** Everything the send may fill, in native units: an amend raises it to the order's new worst case. */
  readonly nativeSize: number;
  readonly marketFilled: boolean;
  /** A conditional send's activation trigger: the walk places it there, as it does a working conditional. */
  readonly trigger?: number;
  /** Set by an amend: its row counts only once the venue shows these terms, and is replaced until then. */
  readonly amended?: true;
}

export interface EnforcedRiskReservation extends ReservationTerms {
  /** The admission key: one per send, scaled leg, chase or TWAP. */
  readonly sendId: string;
  /** Ids its order or algo can show under: the minted client order id, then the venue ids from the ack. */
  readonly orderIds: readonly string[];
  readonly account: string;
  readonly symbol: string;
  readonly side: OrderSide;
  /**
   * Set when the send was answered or timed out: the earliest issue time of a venue read that can
   * release it, at least one venue round trip later. Absent while it is in flight.
   */
  readonly readAfter?: number;
  /** Native size of its own fills the store position has absorbed. */
  readonly absorbedNative: number;
  /** An amend not yet answered: what a definitive refusal restores, null when the amend created it. */
  readonly pendingAmend?: { readonly revertTo: ReservationTerms | null };
}

/** The position a fill moves: one-way mode's signed net size, or a hedge mode leg. */
export type ReservationLeg = 'net' | 'long' | 'short';

export interface ReservationFill {
  /** The reservation it belongs to; absent for a fill of any other order on the trade. */
  readonly sendId?: string;
  /** Signed move it makes in its leg's position. */
  readonly signedNative: number;
  readonly price: number;
  /** When the host heard it, on the clock `readAfter` and venue reads use. */
  readonly heardAt: number;
}

/**
 * Every fill heard on one trade leg since `baseline`, the store position before the first of them.
 * Null baseline: a fill had an unreadable size, or a released send may have filled unheard, so nothing
 * absorbs until a venue read resyncs it.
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

type Trade = { readonly account: string; readonly symbol: string };
const onTrade = (account: string, symbol: string) => (item: Trade) =>
  item.account === account && item.symbol === symbol;
const validPrice = (price: number | undefined): price is number =>
  typeof price === 'number' && Number.isFinite(price) && price > 0;
const validSize = (size: number) => Number.isFinite(size) && size >= 0;
const matches = (r: EnforcedRiskReservation, id: string | undefined) => id !== undefined && r.orderIds.includes(id);
const ownFills = (state: EnforcedRiskReservations, sendId: string) =>
  state.journals.flatMap((journal) => journal.fills.filter((fill) => fill.sendId === sendId));
const sumAbs = (fills: readonly ReservationFill[]) =>
  fills.reduce((total, fill) => total + Math.abs(fill.signedNative), 0);
/** Float noise relative to the magnitudes summed: never enough to cover a real lot. */
const near = (a: number, b: number, scale: number) => Math.abs(a - b) <= 1e-9 * Math.max(1, scale);
const signedMove = (leg: ReservationLeg, side: OrderSide, size: number) =>
  (leg === 'short') === (side === OrderSide.Sell) ? size : -size;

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

/** A send leaves: its fills stay in their journals, as fills of an order no reservation holds. */
const withoutSends = (state: EnforcedRiskReservations, gone: ReadonlySet<string>): EnforcedRiskReservations => {
  if (gone.size === 0) return state;
  const unowned = (fill: ReservationFill): ReservationFill => {
    if (fill.sendId === undefined || !gone.has(fill.sendId)) return fill;
    const { sendId: _, ...rest } = fill;
    return rest;
  };
  return dropIdleJournals({
    sends: state.sends.filter((r) => !gone.has(r.sendId)),
    journals: state.journals.map((journal) => ({ ...journal, fills: journal.fills.map(unowned) })),
  });
};

/** A journal protects nothing once its trade holds no send; the next send's fill opens a fresh one. */
const dropIdleJournals = (state: EnforcedRiskReservations): EnforcedRiskReservations => {
  const journals = state.journals.filter((journal) => state.sends.some(onTrade(journal.account, journal.symbol)));
  return journals.length === state.journals.length ? state : { ...state, journals };
};

/** Fully filled and every fill absorbed: the position now counts all of it. */
const releaseAbsorbed = (state: EnforcedRiskReservations): EnforcedRiskReservations => {
  const done = state.sends.filter(
    (r) =>
      ownFills(state, r.sendId).length === 0 &&
      r.nativeSize - r.absorbedNative <= 1e-9 * Math.max(1, r.nativeSize) &&
      !r.pendingAmend,
  );
  return withoutSends(state, new Set(done.map((r) => r.sendId)));
};

export type NewReservation = Omit<EnforcedRiskReservation, 'absorbedNative' | 'readAfter' | 'pendingAmend' | 'amended'>;

/**
 * Admission: call in the same synchronous step as the `enforceOpeningRisk` that admitted the send,
 * with no await between, so a second send never reads the budget without it. One per scaled leg.
 */
export const reserveSend = (state: EnforcedRiskReservations, send: NewReservation): EnforcedRiskReservations => {
  if (state.sends.some((r) => r.sendId === send.sendId)) {
    throw new Error(`enforced risk: send ${send.sendId} is already reserved`);
  }
  return { ...state, sends: [...state.sends, { ...send, absorbedNative: 0 }] };
};

/** The send was answered or timed out: bind its venue ids and the earliest read that can release it. */
export const acknowledgeSend = (
  state: EnforcedRiskReservations,
  sendId: string,
  ack: { readonly orderIds?: readonly string[]; readonly readAfter: number },
): EnforcedRiskReservations => ({
  ...state,
  sends: state.sends.map((r) => {
    if (r.sendId !== sendId) return r;
    const { pendingAmend: _, ...settled } = r;
    return {
      ...settled,
      orderIds: [...new Set([...r.orderIds, ...(ack.orderIds ?? [])])],
      readAfter: Math.max(r.readAfter ?? -Infinity, ack.readAfter),
    };
  }),
});

/** Rule 1: nothing reached the venue. An unanswered amend reverts to the terms before it. */
export const releaseNotSent = (state: EnforcedRiskReservations, sendId: string): EnforcedRiskReservations => {
  const r = state.sends.find((o) => o.sendId === sendId);
  if (!r) return state;
  const revertTo = r.pendingAmend?.revertTo;
  if (revertTo) {
    const { pendingAmend: _, price: _p, nativeSize: _n, marketFilled: _m, trigger: _t, amended: _a, ...rest } = r;
    return { ...state, sends: state.sends.map((o) => (o === r ? { ...rest, ...revertTo } : o)) };
  }
  return withoutSends(state, new Set([sendId]));
};

const mayHaveFilledUnheard = (state: EnforcedRiskReservations, r: EnforcedRiskReservation) =>
  unexplained(state, r) > 1e-9 * Math.max(1, r.nativeSize);

/** A released send's unheard fills may sit in the position, where they would read as another send's. */
const blindJournals = (state: EnforcedRiskReservations, trade: Trade, at: number): EnforcedRiskReservations => ({
  ...state,
  journals: state.journals.map((journal) =>
    onTrade(trade.account, trade.symbol)(journal)
      ? { ...journal, baseline: null, baselineAt: Math.max(journal.baselineAt, at) }
      : journal,
  ),
});

/** Rule 5: the trader checked the venue at `at` and cleared it. */
export const clearReservation = (
  state: EnforcedRiskReservations,
  sendId: string,
  at: number,
): EnforcedRiskReservations => {
  const r = state.sends.find((o) => o.sendId === sendId);
  if (!r) return state;
  const cleared = withoutSends(state, new Set([sendId]));
  return mayHaveFilledUnheard(state, r) ? blindJournals(cleared, r, at) : cleared;
};

export interface ReservationAmend extends Omit<ReservationTerms, 'nativeSize' | 'amended'> {
  readonly orderId: string;
  readonly account: string;
  readonly symbol: string;
  readonly side: OrderSide;
  /** The order's full remaining after the amend, at its worst. */
  readonly nativeRemaining: number;
}

/** The send id an amend of `orderId` is held under: its send's, or one the amend creates. */
export const amendSendId = (state: EnforcedRiskReservations, orderId: string) =>
  state.sends.find((r) => matches(r, orderId))?.sendId ?? `amend:${orderId}`;

/**
 * A risk-adding amend of a resting opening order, reserved like a send: it holds the order's full new
 * worst case and replaces the order's row until the venue shows the new terms. Settle it under
 * `amendSendId` with `acknowledgeSend` or `releaseNotSent`.
 */
export const reserveAmend = (state: EnforcedRiskReservations, amend: ReservationAmend): EnforcedRiskReservations => {
  const { orderId, account, symbol, side, nativeRemaining, ...terms } = amend;
  const held = state.sends.find((r) => matches(r, orderId));
  const heard = held ? held.absorbedNative + sumAbs(ownFills(state, held.sendId)) : 0;
  const next: ReservationTerms = { ...termsOf({ ...terms, nativeSize: heard + nativeRemaining }), amended: true };
  if (held) {
    const { price: _p, nativeSize: _n, marketFilled: _m, trigger: _t, amended: _a, ...rest } = held;
    const amended = { ...rest, ...next, pendingAmend: { revertTo: held.pendingAmend?.revertTo ?? termsOf(held) } };
    return { ...state, sends: state.sends.map((r) => (r === held ? amended : r)) };
  }
  return {
    ...state,
    sends: [
      ...state.sends,
      {
        sendId: `amend:${orderId}`,
        orderIds: [orderId],
        account,
        symbol,
        side,
        ...next,
        absorbedNative: 0,
        pendingAmend: { revertTo: null },
      },
    ],
  };
};

export interface ReservationFillEvent {
  readonly account: string;
  readonly symbol: string;
  readonly leg: ReservationLeg;
  readonly side: OrderSide;
  /** One execution, native; on a venue whose fill units are not verified the host records none. */
  readonly nativeSize: number;
  readonly price: number;
  readonly orderId?: string;
  readonly clientOrderId?: string;
  readonly heardAt: number;
}

/**
 * Journal one fill of any order on the trade, reduce-only included: every fill is needed to tell
 * which ones the position holds. `positionBefore` is the store's leg position as the fill is heard.
 */
export const recordFill = (
  state: EnforcedRiskReservations,
  event: ReservationFillEvent,
  positionBefore: number | null,
): EnforcedRiskReservations => {
  const { account, symbol, leg } = event;
  const owner = state.sends.find(
    (r) =>
      onTrade(account, symbol)(r) &&
      r.side === event.side &&
      (matches(r, event.orderId) || matches(r, event.clientOrderId)),
  );
  const journal = state.journals.find((j) => onTrade(account, symbol)(j) && j.leg === leg);
  // with nothing held on the trade there is nothing to tell apart
  if (!state.sends.some(onTrade(account, symbol))) return state;
  const readable = Number.isFinite(event.nativeSize) && event.nativeSize > 0;
  const fill: ReservationFill = {
    ...(owner ? { sendId: owner.sendId } : {}),
    signedNative: readable ? signedMove(leg, event.side, event.nativeSize) : 0,
    price: event.price,
    heardAt: event.heardAt,
  };
  const baseline = journal
    ? journal.baseline
    : positionBefore !== null && Number.isFinite(positionBefore)
      ? positionBefore
      : null;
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
  const tolerance = 1e-9 * Math.max(1, scale);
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

/** How far held sends' unheard fills could have moved a leg: a send moves only its own side's legs. */
const unheardRange = (
  state: EnforcedRiskReservations,
  held: readonly EnforcedRiskReservation[],
  leg: ReservationLeg,
) => {
  let min = 0;
  let max = 0;
  for (const r of held) {
    if ((leg === 'long' && r.side !== OrderSide.Buy) || (leg === 'short' && r.side !== OrderSide.Sell)) continue;
    const move = signedMove(leg, r.side, Math.max(0, unexplained(state, r)));
    if (move < 0) min += move;
    else max += move;
  }
  return { min, max };
};

/**
 * Rule 3, on every store position frame: a held send's fill is absorbed once the position certainly
 * holds it. Every held send may have filled unheard up to what its heard fills leave unexplained, so a
 * move such a fill could explain never reads as another send's fill.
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
    if (!ours(journal) || journal.baseline === null || now === null || now === undefined || !Number.isFinite(now)) {
      return journal;
    }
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
  return releaseAbsorbed(dropIdleJournals({ sends, journals }));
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
 * each answered send whose order the read shows absent or final; a send with no venue id only when no
 * opening order is open on its side at all. A read issued no earlier than a journal's `baselineAt`
 * resyncs it: fills heard before the read are in its positions. An older one leaves the journal blind
 * when a send it released may have filled unheard.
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
      .filter((r) => ours(r) && r.readAfter !== undefined && read.issuedAt >= r.readAfter && !r.pendingAmend)
      .filter((r) =>
        r.orderIds.length > 0
          ? !live.some((o) => matches(r, o.id) || matches(r, o.clientOrderId))
          : !live.some((o) => o.side === r.side && !o.reduceOnly && !o.close),
      )
      .map((r) => r.sendId),
  );
  const credit = new Map<string, number>();
  const stale = new Set<ReservationFillJournal>();
  const journals = state.journals.map((journal) => {
    if (!ours(journal)) return journal;
    const at = read.positions[journal.leg];
    if (at === null || at === undefined || !Number.isFinite(at) || read.issuedAt < journal.baselineAt) {
      stale.add(journal);
      return journal;
    }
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
  const credited = { sends, journals };
  const blind = credited.sends.some((r) => gone.has(r.sendId) && mayHaveFilledUnheard(credited, r));
  const released = withoutSends(credited, gone);
  const result = blind
    ? {
        ...released,
        journals: released.journals.map((journal) =>
          stale.has(journal)
            ? { ...journal, baseline: null, baselineAt: Math.max(journal.baselineAt, read.issuedAt) }
            : journal,
        ),
      }
    : released;
  return releaseAbsorbed(dropIdleJournals(result));
};

/** An amended order's row counts only once it shows the amend's price (and trigger). */
const showsTerms = (r: EnforcedRiskReservation, order: Order) => {
  const same = (a: number | undefined, b: number) => a !== undefined && near(a, b, Math.abs(b));
  if (r.trigger === undefined) return same(order.price, r.price);
  return same(order.price, r.trigger) && (r.marketFilled || same(order.extra?.conditionalOrderPrice, r.price));
};

/**
 * The book the gate reads: each held send counts once beside its own live row. Its heard fills not yet
 * absorbed count as filled lots at their fill price; what neither they nor its row cover counts at its
 * terms. A chase or TWAP entry in `extraEntries` with the send's algo id deduplicates the same way.
 */
export const withReservations = (
  book: EnforcedRiskBook,
  state: EnforcedRiskReservations,
  account: string,
  symbol: string,
): EnforcedRiskBook => {
  const held = state.sends.filter(onTrade(account, symbol));
  if (held.length === 0) return book;
  const replaced = new Set<Order>();
  const entries: EnforcedRiskWorkingEntry[] = [];
  for (const r of held) {
    let covered = 0;
    for (const order of book.orders) {
      if (!isWorkingOpeningOrder(order, r.side) || !(matches(r, order.id) || matches(r, order.clientOrderId))) continue;
      if (r.amended && !showsTerms(r, order)) {
        replaced.add(order);
        continue;
      }
      const remaining = book.nativeRemaining(order);
      if (validSize(remaining)) covered += remaining;
    }
    for (const entry of book.extraEntries ?? []) {
      if (entry.side === r.side && matches(r, entry.id) && validSize(entry.nativeSize)) covered += entry.nativeSize;
    }
    const fills = ownFills(state, r.sendId);
    for (const fill of fills) {
      entries.push({
        side: r.side,
        price: validPrice(fill.price) ? fill.price : r.price,
        nativeSize: Math.abs(fill.signedNative),
        marketFilled: true,
      });
    }
    const pending = r.nativeSize - r.absorbedNative - sumAbs(fills) - covered;
    if (pending > 1e-9 * Math.max(1, r.nativeSize)) {
      entries.push({
        side: r.side,
        price: r.price,
        nativeSize: pending,
        marketFilled: r.marketFilled,
        ...(r.trigger === undefined ? {} : { trigger: r.trigger }),
      });
    }
  }
  return {
    ...book,
    orders: replaced.size === 0 ? book.orders : book.orders.filter((order) => !replaced.has(order)),
    extraEntries: [...(book.extraEntries ?? []), ...entries],
  };
};

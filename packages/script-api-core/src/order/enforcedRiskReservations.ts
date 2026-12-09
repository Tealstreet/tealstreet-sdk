import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskWorkingEntry } from './enforcedRisk';

import { OrderSide, OrderStatus } from '@tealstreet/safe-cex/src/types';

/**
 * Opening sends whose outcome is Unknown (TEAL-43), reserved against the enforced-risk
 * budget. An Unknown send is never treated as sent or as not sent: its full size stays
 * reserved until the order shows up, the position grows by it, or the trader dismisses the
 * unknown-order notice after checking (it then counts as filled until its order says
 * otherwise). Nothing releases it on a timer or a lookup, because no lookup proves "not
 * placed". Pure state: the host keeps it (in memory, so a reload drops it, and a placed
 * order then shows in the store anyway).
 */
export interface EnforcedRiskReservation {
  readonly clientOrderId: string;
  readonly account: string;
  readonly symbol: string;
  readonly side: OrderSide;
  readonly price: number;
  readonly nativeSize: number;
  readonly marketFilled: boolean;
  /**
   * The admitted leg's activation trigger, for a conditional send: the walk places it at its trigger
   * as it does a working conditional entry. Absent for an ordinary order.
   */
  readonly trigger?: number;
  /** Native size of the opening side's position when the send went Unknown; null when unknown. */
  readonly positionNativeAtSend: number | null;
  /**
   * Released by position growth: no longer reserved, but kept while a send still reserved could
   * prove that growth was its own, which reserves this one again.
   */
  readonly releasedByGrowth?: true;
  /**
   * Its order has shown and may still fill, or the trader dismissed it: no longer reserved, kept until
   * its order is final or gone from the store, with the growth its side's ledger counted for it.
   */
  readonly seenGrowth?: number;
  /**
   * Re-recorded after its order was seen: the growth its side's ledger already charged for it, which
   * its next sighting settles against rather than charging again.
   */
  readonly chargedGrowth?: number;
}

/**
 * The growth one side has accounted for since its ledger opened, across calls. Growth since then,
 * less what seen orders spent, is what Unknown sends can have filled; growth releases never take
 * more than that, so one fill never releases two sends.
 */
export interface ReservationSideLedger {
  readonly account: string;
  readonly symbol: string;
  readonly side: OrderSide;
  /** The position when the side's first open send went Unknown; null when unknown (no growth release). */
  readonly positionAtOpen: number | null;
  /** Growth seen orders filled or may still fill, and growth settled releases took. */
  readonly spentGrowth: number;
}

export interface EnforcedRiskReservations {
  readonly sends: readonly EnforcedRiskReservation[];
  readonly ledgers: readonly ReservationSideLedger[];
}

export const NO_RESERVATIONS: EnforcedRiskReservations = { sends: [], ledgers: [] };

type SideKey = Pick<EnforcedRiskReservation, 'account' | 'symbol' | 'side'>;
const sameSide = (a: SideKey, b: SideKey) => a.account === b.account && a.symbol === b.symbol && a.side === b.side;
const isReserved = (r: EnforcedRiskReservation) => !r.releasedByGrowth && r.seenGrowth === undefined;
/**
 * `need` fits in `room`, allowing for float noise: in the sum `need` (relative to it) and in the
 * position values `room` was measured from (a few ulps of `scale`, their magnitude).
 */
const fits = (need: number, room: number, scale: number) =>
  need <= room + 1e-9 * Math.abs(need) + 8 * Number.EPSILON * scale;
/** A new release needs measured growth: the slack only covers growth short by rounding, never none. */
const grownBy = (need: number, growth: number, scale: number) => growth > 0 && fits(need, growth, scale);

/** A side's ledger closes once nothing on that side is left to account for. */
const closeIdleLedgers = (state: EnforcedRiskReservations): EnforcedRiskReservations => {
  const ledgers = state.ledgers.filter((ledger) => state.sends.some((r) => sameSide(r, ledger)));
  return ledgers.length === state.ledgers.length ? state : { ...state, ledgers };
};

export const reserveUnknownSend = (
  state: EnforcedRiskReservations,
  reservation: EnforcedRiskReservation,
): EnforcedRiskReservations => {
  const previous = state.sends.find((r) => r.clientOrderId === reservation.clientOrderId);
  // the send is reserved again, but what its side's ledger charged for its order stays linked to it
  const charged =
    previous && sameSide(previous, reservation) ? (previous.seenGrowth ?? previous.chargedGrowth) : undefined;
  const { seenGrowth: _seen, releasedByGrowth: _released, chargedGrowth: _charged, ...inputs } = reservation;
  const recorded: EnforcedRiskReservation = charged === undefined ? inputs : { ...inputs, chargedGrowth: charged };
  const sends = [...state.sends.filter((r) => r !== previous), recorded];
  const opened = state.ledgers.some((ledger) => sameSide(ledger, reservation));
  const ledgers = opened
    ? state.ledgers
    : [
        ...state.ledgers,
        {
          account: reservation.account,
          symbol: reservation.symbol,
          side: reservation.side,
          positionAtOpen: reservation.positionNativeAtSend,
          spentGrowth: 0,
        },
      ];
  return closeIdleLedgers({ sends, ledgers });
};

/**
 * The trader checked the venue and dismissed the notice. The send is no longer reserved, but it is
 * kept as a seen order that filled its whole size: that size is spent, and it stays until its order
 * is final or absent from the store, so a later send never reads its fills as its own. A seen order
 * is already that. Every growth release on its side is reserved again at once, since any of them may
 * have been this send's fill; the next reconcile releases those the remaining growth still covers.
 */
export const dismissReservation = (
  state: EnforcedRiskReservations,
  clientOrderId: string,
): EnforcedRiskReservations => {
  const dismissed = state.sends.find((r) => r.clientOrderId === clientOrderId);
  if (!dismissed || dismissed.seenGrowth !== undefined) return state;
  const charged = dismissed.chargedGrowth ?? 0;
  const spent = Math.max(0, dismissed.nativeSize - charged);
  const { releasedByGrowth: _, chargedGrowth: _charged, ...kept } = dismissed;
  return {
    sends: state.sends.map((r) => {
      if (r === dismissed) return { ...kept, seenGrowth: charged + spent };
      if (!r.releasedByGrowth || !sameSide(r, dismissed)) return r;
      const { releasedByGrowth: _released, ...reserved } = r;
      return reserved;
    }),
    ledgers:
      spent > 0
        ? state.ledgers.map((ledger) =>
            sameSide(ledger, dismissed) ? { ...ledger, spentGrowth: ledger.spentGrowth + spent } : ledger,
          )
        : state.ledgers,
  };
};

export interface ReservationOrderEvidence extends Pick<Order, 'id' | 'clientOrderId' | 'status'> {
  /** Native size the order has filled (its fill is already in the position); null when unreadable. */
  readonly filledNative: number | null;
}

export interface ReservationEvidence {
  /** Every order the store holds for this account and symbol, in any status. */
  readonly orders: readonly ReservationOrderEvidence[];
  /** Current native position size per side; null when unknown. */
  readonly positionNative: { readonly long: number | null; readonly short: number | null };
}

const FINAL_FILL = new Set<string>([OrderStatus.Closed, OrderStatus.Canceled]);

const readableFill = (filled: number | null) =>
  filled !== null && Number.isFinite(filled) && filled >= 0 ? filled : null;

/**
 * Position growth a seen order accounts for: its fill once it can fill no more, otherwise
 * everything it may still fill, so a fill that lands after the order was seen spends nothing
 * twice. An unreadable fill spends the reserved size.
 */
const growthOfSeenOrder = (r: EnforcedRiskReservation, order: ReservationOrderEvidence): number => {
  const filled = readableFill(order.filledNative);
  if (filled === null) return r.nativeSize;
  return FINAL_FILL.has(order.status) ? filled : Math.max(filled, r.nativeSize);
};

/**
 * Release what the store now shows: the order itself (it then counts as a working order),
 * or position growth of at least the reserved size (it then counts in the position).
 *
 * Each side keeps a ledger across calls. Growth since it opened, less what seen orders filled or may
 * still fill, is all the Unknown sends can have filled; growth releases together never take more.
 * Growth alone cannot say which send filled, so a growth release is a guess: when a seen order
 * later shows that growth was its own, the room shrinks and releases are undone until they fit
 * again, reserving those sends again. One fill therefore never releases two sends, whether the
 * order or the position shows it first, in this call or a later one. A send also needs growth of
 * its own size since it went Unknown. Returns the same state when nothing changed.
 */
export const releaseSeenReservations = (
  state: EnforcedRiskReservations,
  account: string,
  symbol: string,
  evidence: ReservationEvidence,
): EnforcedRiskReservations => {
  const seen = new Map<string, ReservationOrderEvidence>();
  for (const order of evidence.orders) {
    // a Creating row can be this app's own placeholder; any other status means the venue has it
    if (order.status === OrderStatus.Creating) continue;
    // some venues return the caller's id as the order id (as `orderCarriesClientOrderId` matches)
    seen.set(order.id, order);
    if (order.clientOrderId) seen.set(order.clientOrderId, order);
  }
  const ours = (key: SideKey) => key.account === account && key.symbol === symbol;
  let changed = false;
  const spentBySide = new Map<OrderSide, number>();
  const spend = (side: OrderSide, growth: number) => {
    if (growth !== 0) spentBySide.set(side, (spentBySide.get(side) ?? 0) + growth);
  };

  // order evidence first: its growth must be spent before any send claims the same growth
  let sends = state.sends.flatMap((r): EnforcedRiskReservation[] => {
    if (!ours(r)) return [r];
    const order = seen.get(r.clientOrderId);
    if (r.seenGrowth !== undefined) {
      // gone from the store: whatever it filled stays spent
      if (!order) {
        changed = true;
        return [];
      }
      if (!FINAL_FILL.has(order.status)) {
        // a fill past the charge (an amend can grow the order) spends the extra growth now
        const growth = Math.max(r.seenGrowth, growthOfSeenOrder(r, order));
        if (growth === r.seenGrowth) return [r];
        changed = true;
        spend(r.side, growth - r.seenGrowth);
        return [{ ...r, seenGrowth: growth }];
      }
      changed = true;
      // final: what it really filled replaces what may still have come
      const filled = readableFill(order.filledNative);
      if (filled !== null) spend(r.side, filled - r.seenGrowth);
      return [];
    }
    if (!order) return [r];
    changed = true;
    const growth = growthOfSeenOrder(r, order);
    spend(r.side, growth - (r.chargedGrowth ?? 0));
    if (FINAL_FILL.has(order.status)) return [];
    const { releasedByGrowth: _, chargedGrowth: _charged, ...placed } = r;
    return [{ ...placed, seenGrowth: growth }];
  });

  let ledgers = state.ledgers.map((ledger) => {
    const spent = ours(ledger) ? spentBySide.get(ledger.side) : undefined;
    return spent === undefined ? ledger : { ...ledger, spentGrowth: ledger.spentGrowth + spent };
  });

  for (const ledger of ledgers) {
    if (!ours(ledger) || ledger.positionAtOpen === null) continue;
    const now = ledger.side === OrderSide.Buy ? evidence.positionNative.long : evidence.positionNative.short;
    // with no position to measure, nothing shows the releases still fit (a seen order or a dismissal may
    // have taken their room since): undo them all until a position is known again
    const room = now === null ? -Infinity : now - ledger.positionAtOpen - ledger.spentGrowth;
    const scale = Math.abs(now ?? 0) + Math.abs(ledger.positionAtOpen) + Math.abs(ledger.spentGrowth);
    const onSide = (r: EnforcedRiskReservation) => sameSide(r, ledger);
    let released = sends.filter((r) => onSide(r) && r.releasedByGrowth).reduce((t, r) => t + r.nativeSize, 0);
    // a seen order took growth a release counted on: undo the latest releases until they fit
    for (let i = sends.length - 1; i >= 0 && !fits(released, room, scale); i--) {
      const r = sends[i];
      if (!onSide(r) || !r.releasedByGrowth) continue;
      const { releasedByGrowth: _, ...reserved } = r;
      sends = sends.map((o) => (o === r ? reserved : o));
      released -= r.nativeSize;
      changed = true;
    }
    for (const r of sends) {
      if (now === null) break;
      if (!onSide(r) || !isReserved(r) || r.positionNativeAtSend === null) continue;
      const sinceSend = now - r.positionNativeAtSend;
      if (!grownBy(r.nativeSize, sinceSend, Math.abs(now) + Math.abs(r.positionNativeAtSend))) continue;
      if (!grownBy(released + r.nativeSize, room, scale)) continue;
      sends = sends.map((o) => (o === r ? { ...o, releasedByGrowth: true } : o));
      released += r.nativeSize;
      changed = true;
    }
    // With nothing on the side still reserved, releases that fit a measured room fit only if every one
    // of them filled: they can no longer be wrong, so their growth stays spent.
    if (now !== null && released > 0 && !sends.some((r) => onSide(r) && isReserved(r))) {
      sends = sends.filter((r) => !(onSide(r) && r.releasedByGrowth));
      changed = true;
      ledgers = ledgers.map((o) => (o === ledger ? { ...o, spentGrowth: o.spentGrowth + released } : o));
    }
  }
  if (!changed) return state;
  return closeIdleLedgers({ sends, ledgers });
};

/** The reservations as working entries for `EnforcedRiskBook.extraEntries`. */
export const reservedEntries = (
  state: EnforcedRiskReservations,
  account: string,
  symbol: string,
): EnforcedRiskWorkingEntry[] =>
  state.sends
    .filter((r) => r.account === account && r.symbol === symbol && isReserved(r))
    .map(({ side, price, nativeSize, marketFilled, trigger }) => ({
      side,
      price,
      nativeSize,
      marketFilled,
      ...(trigger === undefined ? {} : { trigger }),
    }));

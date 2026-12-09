import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskWorkingEntry } from './enforcedRisk';

import { OrderSide } from '@tealstreet/safe-cex/src/types';

/**
 * Opening sends whose outcome is Unknown (TEAL-43), reserved against the enforced-risk
 * budget. An Unknown send is never treated as sent or as not sent: its full size stays
 * reserved until the order shows up, the position grows by it, or the trader dismisses the
 * unknown-order notice after checking. Nothing releases it on a timer or a lookup, because
 * no lookup proves "not placed". Pure state: the host keeps it (in memory, so a reload drops
 * it, and a placed order then shows in the store anyway).
 */
export interface EnforcedRiskReservation {
  readonly clientOrderId: string;
  readonly account: string;
  readonly symbol: string;
  readonly side: OrderSide;
  readonly price: number;
  readonly nativeSize: number;
  readonly marketFilled: boolean;
  /** Native size of the opening side's position when the send went Unknown; null when unknown. */
  readonly positionNativeAtSend: number | null;
}

export type EnforcedRiskReservations = readonly EnforcedRiskReservation[];

export const reserveUnknownSend = (
  state: EnforcedRiskReservations,
  reservation: EnforcedRiskReservation,
): EnforcedRiskReservations => [...state.filter((r) => r.clientOrderId !== reservation.clientOrderId), reservation];

/** The trader checked the venue and dismissed the notice. */
export const dismissReservation = (state: EnforcedRiskReservations, clientOrderId: string): EnforcedRiskReservations =>
  state.some((r) => r.clientOrderId === clientOrderId) ? state.filter((r) => r.clientOrderId !== clientOrderId) : state;

export interface ReservationEvidence {
  /** Every order the store holds for this account and symbol, in any status. */
  readonly orders: readonly Pick<Order, 'id' | 'clientOrderId'>[];
  /** Current native position size per side; null when unknown. */
  readonly positionNative: { readonly long: number | null; readonly short: number | null };
}

/**
 * Release what the store now shows: the order itself (it then counts as a working order),
 * or position growth of at least the reserved size (it then counts in the position).
 * Returns the same array when nothing changed.
 */
export const releaseSeenReservations = (
  state: EnforcedRiskReservations,
  account: string,
  symbol: string,
  evidence: ReservationEvidence,
): EnforcedRiskReservations => {
  const seen = new Set<string>();
  for (const order of evidence.orders) {
    seen.add(order.id);
    if (order.clientOrderId) seen.add(order.clientOrderId);
  }
  const next = state.filter((r) => {
    if (r.account !== account || r.symbol !== symbol) return true;
    if (seen.has(r.clientOrderId)) return false;
    const now = r.side === OrderSide.Buy ? evidence.positionNative.long : evidence.positionNative.short;
    if (r.positionNativeAtSend === null || now === null) return true;
    return now - r.positionNativeAtSend < r.nativeSize * (1 - 1e-9);
  });
  return next.length === state.length ? state : next;
};

/** The reservations as working entries for `EnforcedRiskBook.extraEntries`. */
export const reservedEntries = (
  state: EnforcedRiskReservations,
  account: string,
  symbol: string,
): EnforcedRiskWorkingEntry[] =>
  state
    .filter((r) => r.account === account && r.symbol === symbol)
    .map(({ side, price, nativeSize, marketFilled }) => ({ side, price, nativeSize, marketFilled }));

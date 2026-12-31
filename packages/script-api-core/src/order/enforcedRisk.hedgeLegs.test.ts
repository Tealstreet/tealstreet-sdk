import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook } from './enforcedRisk';

import { describe, expect, it } from 'vitest';

import { OrderSide, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideEnforcedRisk, decideStopEdit, isWorkingOpeningOrder, readEnforcedRiskBudget } from './enforcedRisk';
import { enforcedRiskBook, LINEAR_BTCUSDT, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';
import { NO_RESERVATIONS, reserveRestingEntries, withReservations } from './enforcedRiskReservations';

/**
 * TEAL-487: Binance hedge mode never marks a closer reduce-only, so a long leg's take profit is a plain sell. Without
 * the host's `legOf` it reads as a short entry; with it, it is the long leg's and opens nothing. Mirrored for a short.
 */
const hedged = { positionMode: PositionMode.Hedged };

describe('enforced risk reads hedge closers by their leg (TEAL-487)', () => {
  for (const leg of [PositionSide.Long, PositionSide.Short]) {
    const isLong = leg === PositionSide.Long;
    const other = isLong ? PositionSide.Short : PositionSide.Long;
    // the reference stays 60,000 either way
    const at = (price: number) => (isLong ? price : 120_000 - price);
    const closingSide = isLong ? OrderSide.Sell : OrderSide.Buy;

    /** `leg` open 0.05 @ 60,000 with a whole stop, its take profit a plain (not reduce-only) limit on its own leg. */
    const closer = () =>
      limitEntry(other, at(60_500), 0.05, { id: 'tp', side: closingSide, reduceOnly: false, type: OrderType.Limit });
    const legs = new Map<string, PositionSide>([['tp', leg]]);
    const legOf = (order: Order) => legs.get(order.id);
    const book = (extra: Partial<EnforcedRiskBook> = {}, otherOpen = false): EnforcedRiskBook => ({
      ...enforcedRiskBook({
        positions: [
          openPosition(leg, 0.05, 60_000, LINEAR_BTCUSDT, hedged),
          ...(otherOpen ? [openPosition(other, 0.05, 60_000, LINEAR_BTCUSDT, hedged)] : []),
        ],
        orders: [
          stopOrder(leg, at(59_500), 0, { id: 'legStop' }),
          ...(otherOpen ? [stopOrder(other, at(60_800), 0, { id: 'otherStop' })] : []),
          closer(),
        ],
        plannedStops: isLong ? { short: 60_300 } : { long: 59_700 },
      }),
      ...extra,
    });
    const openOther = { side: isLong ? OrderSide.Sell : OrderSide.Buy, positionSide: other };
    const opening = { ...openOther, legs: [{ price: 60_000, nativeSize: 0.01, marketFilled: true }] };

    it(`${leg}: the take profit is no entry on the ${other} leg`, () => {
      const row = book().orders.find((order) => order.id === 'tp') as Order;
      expect(isWorkingOpeningOrder(row, closingSide)).toBe(true);
      expect(isWorkingOpeningOrder(row, closingSide, legOf)).toBe(false);
      // with the take profit read as an entry past the planned stop, the other leg's opening refuses
      expect(decideEnforcedRisk(book(), opening)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      expect(decideEnforcedRisk(book({ legOf }), opening)).toMatchObject({ kind: 'fits' });
      expect(readEnforcedRiskBudget(book(), other)?.committedLoss).toBe(Infinity);
      expect(readEnforcedRiskBudget(book({ legOf }), other)?.committedLoss).toBe(0);
    });

    it(`${leg}: an unknown leg keeps today's fail-closed reading`, () => {
      const unknown = () => undefined;
      expect(decideEnforcedRisk(book({ legOf: unknown }), opening)).toEqual(decideEnforcedRisk(book(), opening));
      expect(readEnforcedRiskBudget(book({ legOf: unknown }), other)).toEqual(readEnforcedRiskBudget(book(), other));
    });

    it(`${leg}: an opening hedge row on its own leg is still an entry`, () => {
      const entry = limitEntry(other, at(60_500), 0.05, { id: 'entry' });
      const ownLeg = (order: Order) => (order.id === 'entry' ? other : undefined);
      expect(isWorkingOpeningOrder(entry, closingSide, ownLeg)).toBe(true);
      const withEntry = { ...book({ legOf: ownLeg }), orders: [...book().orders.filter((o) => o.id !== 'tp'), entry] };
      expect(decideEnforcedRisk(withEntry, opening)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
    });

    it(`${leg}: the take profit does not refuse tightening the ${other} leg's stop (review B of #4183)`, () => {
      const edit = { orderId: 'otherStop', fromPrice: at(60_800), toPrice: at(60_300) };
      expect(decideStopEdit(book({}, true), other, edit, 'refuse')).toMatchObject({ kind: 'refuse' });
      expect(decideStopEdit(book({ legOf }, true), other, edit, 'refuse')).toEqual({ kind: 'allow' });
    });

    it(`${leg}: resting reservations skip the closer and the reserved book keeps the accessor`, () => {
      const options = { at: 0, hedged: true };
      expect(reserveRestingEntries(NO_RESERVATIONS, book(), 'acct', 'BTCUSDT', options).sends).toHaveLength(1);
      expect(reserveRestingEntries(NO_RESERVATIONS, book({ legOf }), 'acct', 'BTCUSDT', options)).toBe(NO_RESERVATIONS);
      const entry = limitEntry(other, at(60_500), 0.05, { id: 'entry' });
      const rows = { ...book({ legOf }), orders: [...book().orders, entry] };
      const state = reserveRestingEntries(NO_RESERVATIONS, rows, 'acct', 'BTCUSDT', options);
      expect(state.sends.map((send) => send.venueOrderIds)).toEqual([['entry']]);
      expect(withReservations(rows, state, 'acct', 'BTCUSDT').legOf).toBe(legOf);
    });

    it(`${leg}: resting reservations read only the rows and how to read them, so a host can pass those alone`, () => {
      const options = { at: 0, hedged: true };
      const entry = limitEntry(other, at(60_500), 0.05, { id: 'entry' });
      const rows = { ...book({ legOf }), orders: [...book().orders, entry] };
      const { orders, nativeRemaining, referencePrice } = rows;
      const alone = { orders, nativeRemaining, referencePrice, legOf };
      const state = reserveRestingEntries(NO_RESERVATIONS, alone, 'acct', 'BTCUSDT', options);
      expect(state.sends).toHaveLength(1);
      expect(state).toEqual(reserveRestingEntries(NO_RESERVATIONS, rows, 'acct', 'BTCUSDT', options));
    });
  }
});

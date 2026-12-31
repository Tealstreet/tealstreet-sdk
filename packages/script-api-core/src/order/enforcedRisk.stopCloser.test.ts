import { describe, expect, it } from 'vitest';
import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { decideStopEdit, type EnforcedRiskBook, type EnforcedRiskWorkingEntry } from './enforcedRisk';
import { enforcedRiskBook, LINEAR_BTCUSDT, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';

const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.5, price: 0.5 } };

for (const side of [PositionSide.Long, PositionSide.Short]) {
  const isLong = side === PositionSide.Long;
  const at = (price: number) => (isLong ? price : 200 - price);
  const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
  const decision = (book: EnforcedRiskBook, from: number, to: number, mode: 'snap' | 'refuse' = 'refuse') =>
    decideStopEdit(book, side, { orderId: 'edit', fromPrice: at(from), toPrice: at(to), reduceOnly: true }, mode);

  describe(`TEAL-695 ${side}`, () => {
    const reservation = (): EnforcedRiskWorkingEntry => ({
      id: 'entry',
      side: entrySide,
      price: at(85),
      nativeSize: 0.5,
      marketFilled: false,
      stop: at(60),
    });
    const known = (extraEntries: readonly EnforcedRiskWorkingEntry[]) =>
      enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 5 },
        positions: [openPosition(side, 1, 100, market)],
        orders: [stopOrder(side, at(70), 2, { id: 'edit' })],
        extraEntries,
      });

    it('admits the same known closer with a single-term reservation as with its working row', () => {
      const reserved = known([reservation()]);
      const row = {
        ...known([]),
        orders: [...known([]).orders, limitEntry(side, at(85), 0.5, { id: 'entry', stopLoss: at(60) })],
      };
      expect(decision(row, 70, 85).kind).toBe('allow');
      for (const mode of ['refuse', 'snap'] as const)
        expect(decision(reserved, 70, 85, mode)).toEqual({ kind: 'allow' });
    });

    it('clears a known beyondLastStop over-read only when the paired reservation worlds still cover it', () => {
      const book = enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 5 },
        positions: [openPosition(side, 1, 100, market)],
        orders: [stopOrder(side, at(75), 2, { id: 'edit' }), stopOrder(side, at(60), 0, { id: 'far' })],
        extraEntries: [
          { id: 'bracketed', side: entrySide, price: at(90), nativeSize: 0.5, marketFilled: false, stop: at(60) },
          { id: 'bare', side: entrySide, price: at(95), nativeSize: 0.5, marketFilled: false, stop: null },
        ],
      });
      for (const mode of ['refuse', 'snap'] as const) expect(decision(book, 75, 95, mode)).toEqual({ kind: 'allow' });
    });

    it('keeps multi-term and unread reservation books outside the proof', () => {
      for (const entry of [
        { ...reservation(), alternateTerms: true as const },
        { ...reservation(), latestRest: at(80) },
        { ...reservation(), worstFill: { price: at(90), marketFilled: false } },
        { ...reservation(), bracketUnread: true as const },
      ])
        expect(decision(known([entry]), 70, 85).kind).not.toBe('allow');
    });

    it('does not use duplicated sends or a reservation associated with a working row as independent entries', () => {
      const first = reservation();
      const second = { ...reservation(), id: 'other' };
      const duplicateSend = { ...known([first, second]), reservationOf: () => ({ sendId: 'same-send' }) };
      expect(decision(duplicateSend, 70, 85).kind).not.toBe('allow');
      const base = known([first]);
      const associated = {
        ...base,
        orders: [...base.orders, limitEntry(side, at(85), 0.5, { id: 'matched', stopLoss: at(60) })],
        reservationOf: () => ({ sendId: 'amend', orderId: 'matched' }),
      };
      expect(decision(associated, 70, 85).kind).not.toBe('allow');
    });

    const atOnce = (stop: number | null = at(80), size = 0.5) => {
      const book = enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 20 },
        positions: [openPosition(side, 1, 100, market)],
        orders: [
          stopOrder(side, at(101), 0, { id: 'immediate' }),
          stopOrder(side, at(90), 0, { id: 'edit' }),
          limitEntry(side, at(95), 0.5, { id: 'entry', ...(stop === null ? {} : { stopLoss: stop }) }),
        ],
        extraEntries: [{ side: entrySide, price: 100, nativeSize: size, marketFilled: true, stop: null }],
      });
      return { ...book, bracketStopOf: () => stop };
    };

    it('admits a crossing beside an immediate stop once every indivisible fill ordering proves it fits', () => {
      for (const mode of ['refuse', 'snap'] as const) expect(decision(atOnce(), 90, 96, mode).kind).toBe('allow');
    });

    it('still refuses a crossing that strands a stopless entry, and an at-once fill that may split', () => {
      expect(decision(atOnce(null), 90, 96).kind).toBe('refuse');
      expect(decision(atOnce(at(80), 1), 90, 96).kind).toBe('refuse');
    });
  });
}

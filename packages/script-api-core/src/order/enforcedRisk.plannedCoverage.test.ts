import { describe, expect, it } from 'vitest';

import { OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskBook, EnforcedRiskCandidate } from './enforcedRisk';
import { decideEnforcedRisk, decideEntryStopAmend, enforceOpeningRisk, readEnforcedRiskBudget } from './enforcedRisk';
import {
  enforcedRiskBook,
  LINEAR_BTCUSDT,
  limitBuy,
  limitEntry,
  marketBuy,
  marketSell,
  openPosition,
  stopOrder,
} from './enforcedRisk.fixtures';

const escaped = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
/** The refusal's own text with TEAL-551's unbounded-trade warning after it, before any trailing action. */
const refusedWith = (message: string, tail = '') =>
  expect.stringMatching(new RegExp(`^${escaped(message)} The trade is still unbounded\\. [^]*${escaped(tail)}$`));
// A checked cancel is the refusal's one instruction, so no unbounded-trade warning follows it (TEAL-551 review).
const checkedCancel = (message: string, tail = '') => `${message}${tail}`;

for (const side of [PositionSide.Long, PositionSide.Short]) {
  const long = side === PositionSide.Long;
  const key = long ? 'long' : 'short';
  const at = (price: number) => (long ? price : 200 - price);
  const entry = limitEntry(side, at(95), 1, { id: 'unread' });
  const candidate = long ? marketBuy(100, 1) : marketSell(100, 1);
  const book = enforcedRiskBook({
    market: { ...LINEAR_BTCUSDT, takerFee: 0 },
    bufferBps: 0,
    referencePrice: 100,
    maxLoss: { kind: 'amount', value: 50 },
    plannedStops: { [key]: at(90) },
    farthestBrackets: { [key]: at(80) },
    orders: [entry],
  });

  describe(`${side}: planned entry protection (TEAL-540)`, () => {
    it('does not infer an existing entry bracket from a plan or its price record', () => {
      expect(readEnforcedRiskBudget(book, side)).toMatchObject({
        committedLoss: Infinity,
        entriesBeyondLastStop: 1,
      });
      for (const opening of [candidate, { ...candidate, attachedStop: at(80) }]) {
        expect(enforceOpeningRisk(book, opening, 'cap')).toMatchObject({
          send: false,
          decision: {
            kind: 'refuse',
            reason: 'beyondLastStop',
            unknownBracketEntries: [
              { orderId: 'unread', side: long ? OrderSide.Buy : OrderSide.Sell, price: at(95), nativeSize: 1 },
            ],
          },
        });
      }
    });

    it('admits the same book when the existing entry reports its own bracket', () => {
      const known = { ...book, orders: [{ ...entry, stopLoss: at(80) }] };
      expect(readEnforcedRiskBudget(known, side)).toMatchObject({ committedLoss: 15 });
      expect(enforceOpeningRisk(known, candidate, 'cap')).toMatchObject({
        send: true,
        nativeSize: 1,
        decision: { kind: 'fits', committedLoss: 35, maxLoss: 50 },
        sends: [{ bracketStop: at(90) }],
      });
    });

    it('uses a reservation bracket but does not infer one from amend alternatives', () => {
      const reserved = { ...book, bracketStopOf: () => at(80) };
      expect(enforceOpeningRisk(reserved, candidate, 'cap')).toMatchObject({ send: true, nativeSize: 1 });
      for (const stop of [undefined, null]) {
        const pending = { ...book, bracketStopOf: () => stop, knownStopsOf: () => [at(80)] };
        expect(enforceOpeningRisk(pending, candidate, 'cap')).toMatchObject({
          send: false,
          decision: { reason: 'beyondLastStop' },
        });
      }
    });

    it('names unread entries only when cancelling them clears the refusal', () => {
      const beyond = { ...limitBuy(at(85), 1, { attachedStop: at(88) }), side: candidate.side };
      for (const held of [
        book,
        { ...book, orders: [] },
        { ...book, plannedStops: undefined },
        { ...book, plannedStops: undefined, orders: [] },
      ]) {
        const refused = enforceOpeningRisk(held, beyond, 'cap');
        // the unread entry is stranded whatever this order brings, so it is named before the order's own stop
        const reason = held.orders.length > 0 ? 'beyondLastStop' : 'ownStopWrongSide';
        expect(refused).toMatchObject({ send: false, decision: { reason } });
        if (refused.send) throw new Error('expected refusal');
        expect('unknownBracketEntries' in refused.decision).toBe(false);
      }
      const knownBeyond = limitEntry(side, at(85), 1, { id: 'known', stopLoss: at(88) });
      for (const orders of [[knownBeyond], [entry, knownBeyond]]) {
        const refused = enforceOpeningRisk({ ...book, orders }, candidate, 'cap');
        expect(refused).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
        if (refused.send) throw new Error('expected refusal');
        // Master's checked advice can cancel a known-bracket blocker too; verify the complete advertised action.
        expect(refused.decision).toMatchObject({
          unknownBracketEntries: orders.map((order) => ({ orderId: order.id })),
        });
        const ids = new Set(
          refused.decision.kind === 'refuse' ? refused.decision.unknownBracketEntries?.map((item) => item.orderId) : [],
        );
        expect(
          enforceOpeningRisk({ ...book, orders: orders.filter((order) => !ids.has(order.id)) }, candidate, 'cap'),
        ).toMatchObject({ send: true });
      }
      expect(enforceOpeningRisk({ ...book, orders: [] }, candidate, 'cap')).toMatchObject({ send: true });
    });

    it('keeps valid cancellation advice without a plan for both fitting and capped openings', () => {
      const unplanned = { ...book, plannedStops: undefined };
      for (const opening of [
        { ...candidate, attachedStop: at(90) },
        { ...candidate, legs: [{ price: 100, nativeSize: 100, marketFilled: true }], attachedStop: at(60) },
      ]) {
        const refused = enforceOpeningRisk(unplanned, opening, 'cap');
        expect(refused).toMatchObject({
          send: false,
          decision: { reason: 'beyondLastStop', unknownBracketEntries: [{ orderId: 'unread' }] },
        });
        expect(enforceOpeningRisk({ ...unplanned, orders: [] }, opening, 'cap')).toMatchObject({ send: true });
      }
    });

    it('does not tell the trader to cancel a market send or an entry already cancelling', () => {
      const inFlight = {
        ...book,
        orders: [],
        extraEntries: [{ id: 'in-flight', side: candidate.side, price: 100, nativeSize: 1, marketFilled: true }],
      };
      for (const held of [
        inFlight,
        { ...inFlight, orders: [entry] },
        { ...inFlight, orders: [entry], extraEntries: [{ ...inFlight.extraEntries[0], id: entry.id }] },
        { ...book, orders: [{ ...entry, type: OrderType.Market, status: OrderStatus.Creating }] },
        { ...book, orders: [{ ...entry, status: OrderStatus.Canceling }] },
      ]) {
        const refused = enforceOpeningRisk(held, candidate, 'cap');
        expect(refused).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
        if (refused.send) throw new Error('expected refusal');
        expect('unknownBracketEntries' in refused.decision).toBe(false);
      }
    });

    it('keeps exact cancellation and readable-stop advice for repairs that admit the opening', () => {
      const named = `${candidate.side} 1 at ${at(95)}`;
      const why = 'so an entry may fill after the trade has closed, with no stop to close it.';
      for (const mode of ['cap', 'refuse'] as const) {
        expect(enforceOpeningRisk(book, candidate, mode)).toMatchObject({
          send: false,
          message: checkedCancel(
            `Not sent. The resting entry ${named} has no stop loss this app can read, ${why} Cancel it.`,
          ),
        });
        const replacement = {
          ...book,
          entryStopReplacementOf: () => ({ scope: 'order' as const, replacesPrevious: true }),
        };
        expect(enforceOpeningRisk(replacement, candidate, mode)).toMatchObject({
          send: false,
          message: checkedCancel(
            `Not sent. The resting entry ${named} has no stop loss this app can read, ${why} Add a stop loss at ${at(94.9)}, or cancel it.`,
          ),
        });
        expect(enforceOpeningRisk({ ...book, orders: [] }, candidate, mode)).toMatchObject({ send: true });
        expect(
          enforceOpeningRisk({ ...book, orders: [{ ...entry, stopLoss: at(94.9) }] }, candidate, mode),
        ).toMatchObject({ send: true });
      }
    });

    it('keeps cancellation advice when removing the entry makes the request a pure close', () => {
      const held = { ...book, positions: [openPosition(long ? PositionSide.Short : PositionSide.Long, 1, 100)] };
      for (const mode of ['cap', 'refuse'] as const) {
        expect(enforceOpeningRisk(held, candidate, mode)).toMatchObject({
          send: false,
          message: checkedCancel(
            `Not sent: orders already working close the position first, so this order would open. The resting entry ${candidate.side} 1 at ${at(95)} has no stop loss this app can read, so an entry may fill after the trade has closed, with no stop to close it. Cancel it.`,
            ' A reduce-only close goes through.',
          ),
        });
        expect(enforceOpeningRisk({ ...held, orders: [] }, candidate, mode)).toMatchObject({
          send: true,
          nativeSize: 1,
          decision: { kind: 'allow', why: 'reducing' },
        });
      }
    });

    it('offers cancellation in the unbounded warning only for entries the trader can cancel now', () => {
      const stopOnly = 'To protect the trade, add a readable stop loss for the unprotected size.';
      const warningInfo = (outcome: ReturnType<typeof enforceOpeningRisk>) => {
        if (outcome.send) throw new Error('expected refusal');
        const info = outcome.messageInfo;
        const why = info?.kind === 'openingRefused' ? info.params.why : undefined;
        if (why?.kind !== 'unboundedTrade') throw new Error('expected an unbounded-trade warning');
        return why.params;
      };
      const message = (outcome: ReturnType<typeof enforceOpeningRisk>) => (outcome.send ? '' : outcome.message);
      const anonymous = { side: candidate.side, price: at(95), nativeSize: 1, marketFilled: false };
      const inFlight = { id: 'in-flight', side: candidate.side, price: 100, nativeSize: 1, marketFilled: true };
      const named = `${candidate.side} 1 at ${at(95)}`;
      for (const mode of ['cap', 'refuse'] as const) {
        // an anonymous reservation names no order to cancel: only a stop is offered
        const reserved = enforceOpeningRisk({ ...book, orders: [], extraEntries: [anonymous] }, candidate, mode);
        expect(message(reserved)).toMatch(new RegExp(`${escaped(stopOnly)}$`));
        expect(message(reserved)).not.toMatch(/cancel/i);
        expect(warningInfo(reserved)).toMatchObject({ cancellable: false });
        // a cancel in flight is waited on, never asked for again (TEAL-551)
        const leaving = enforceOpeningRisk(
          { ...book, orders: [{ ...entry, status: OrderStatus.Canceling }] },
          candidate,
          mode,
        );
        expect(message(leaving)).toMatch(
          new RegExp(
            `The entry ${escaped(named)} is being cancelled and may fill before the cancel lands; wait for it\\.$`,
          ),
        );
        expect(message(leaving)).not.toMatch(/cancel (it|them)/);
        expect(warningInfo(leaving)).toMatchObject({ entries: [{ orderId: entry.id, cancelling: true }] });
        expect(warningInfo(leaving)).not.toHaveProperty('cancellable');
        // a market send, its own id or the resting order's, is waited on; only the resting entry is named to cancel
        for (const market of [inFlight, { ...inFlight, id: entry.id }]) {
          const pending = enforceOpeningRisk({ ...book, extraEntries: [market] }, candidate, mode);
          expect(message(pending)).toMatch(
            new RegExp(
              `The market order ${escaped(`${candidate.side} 1 at 100`)} is still pending and may fill without a stop loss; wait for its outcome\\. Cancel the resting entry\\.$`,
            ),
          );
          expect(warningInfo(pending).entries).toContainEqual(expect.objectContaining({ price: 100, pending: true }));
          expect(warningInfo(pending)).not.toHaveProperty('cancellable');
        }
      }
      // a checked cancel is the refusal's one instruction, so no warning follows it
      const layer = { id: entry.id, side: candidate.side, price: at(94), nativeSize: 1, marketFilled: false };
      for (const [held, cancel] of [
        [book, 'Cancel it.'],
        [{ ...book, extraEntries: [layer] }, 'Cancel them.'],
      ] as const) {
        for (const mode of ['cap', 'refuse'] as const) {
          const outcome = enforceOpeningRisk(held, candidate, mode);
          expect(message(outcome)).toMatch(new RegExp(`${escaped(cancel)}$`));
          expect(message(outcome)).not.toContain('The trade is still unbounded.');
        }
      }
    });

    it('names blockers without promising cancellation when the candidate still refuses', () => {
      const opening = { ...limitBuy(at(85), 1, { attachedStop: at(88) }), side: candidate.side };
      const message = refusedWith(
        `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. Blocking entries with no readable stop loss: ${candidate.side} 1 at ${at(95)}.`,
      );
      for (const mode of ['cap', 'refuse'] as const) {
        expect(enforceOpeningRisk(book, opening, mode)).toMatchObject({ send: false, message });
        expect(enforceOpeningRisk({ ...book, orders: [] }, opening, mode)).toMatchObject({ send: false });
      }
    });

    it('names every unread blocker beside a separate known-stop cause', () => {
      const second = limitEntry(side, at(94), 0.5, { id: 'second' });
      const known = limitEntry(side, at(85), 1, { id: 'known', stopLoss: at(88) });
      // The checked cancellation of every blocker admits the order, so it is offered and named in the decision.
      expect(enforceOpeningRisk({ ...book, orders: [entry, second, known] }, candidate, 'cap')).toMatchObject({
        send: false,
        message: checkedCancel(
          `Not sent. Cancel the resting entries ${candidate.side} 1 at ${at(95)}, ${candidate.side} 0.5 at ${at(94)} and ${candidate.side} 1 at ${at(85)}, then retry this order.`,
        ),
        decision: { unknownBracketEntries: [{ orderId: entry.id }, { orderId: second.id }, { orderId: known.id }] },
      });
      expect(enforceOpeningRisk({ ...book, orders: [] }, candidate, 'cap')).toMatchObject({ send: true });
      expect(enforceOpeningRisk({ ...book, orders: [known] }, candidate, 'cap')).toMatchObject({ send: false });
    });

    it('names market sends and cancelling entries without offering to cancel them', () => {
      const inFlight = { id: 'in-flight', side: candidate.side, price: 100, nativeSize: 1, marketFilled: true };
      expect(enforceOpeningRisk({ ...book, extraEntries: [inFlight] }, candidate, 'cap')).toMatchObject({
        send: false,
        message: refusedWith(
          `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. Blocking entries with no readable stop loss: ${candidate.side} 1 at ${at(95)} and ${candidate.side} 1 at 100.`,
        ),
      });
      for (const order of [
        { ...entry, status: OrderStatus.Canceling },
        { ...entry, type: OrderType.Market, status: OrderStatus.Creating },
      ]) {
        expect(enforceOpeningRisk({ ...book, orders: [order] }, candidate, 'cap')).toMatchObject({
          send: false,
          message: refusedWith(
            `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. Blocking entries with no readable stop loss: ${candidate.side} 1 at ${at(95)}.`,
          ),
        });
      }
    });

    it('retains uncancellable shared-ID market layers in cancellation probes', () => {
      const resting = { id: 'shared', side: candidate.side, price: at(95), nativeSize: 1, marketFilled: false };
      const market = { id: 'shared', side: candidate.side, price: 100, nativeSize: 1, marketFilled: true };
      for (const mode of ['cap', 'refuse'] as const) {
        for (const inFlight of [market, { ...market, id: 'other' }]) {
          const held = { ...book, orders: [], extraEntries: [resting, inFlight] };
          expect(enforceOpeningRisk(held, candidate, mode)).toMatchObject({
            send: false,
            message: refusedWith(
              `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. Blocking entries with no readable stop loss: ${candidate.side} 1 at ${at(95)} and ${candidate.side} 1 at 100.`,
            ),
          });
          expect(enforceOpeningRisk({ ...held, extraEntries: [inFlight] }, candidate, mode)).toMatchObject({
            send: false,
          });
        }
        const protectedMarket = { ...market, stop: at(80) };
        expect(
          enforceOpeningRisk({ ...book, orders: [], extraEntries: [resting, protectedMarket] }, candidate, mode),
        ).toMatchObject({
          send: false,
          message: checkedCancel(
            `Not sent. The resting entry ${candidate.side} 1 at ${at(95)} has no stop loss this app can read, so an entry may fill after the trade has closed, with no stop to close it. Cancel it.`,
          ),
        });
        expect(
          enforceOpeningRisk({ ...book, orders: [], extraEntries: [protectedMarket] }, candidate, mode),
        ).toMatchObject({ send: true });
      }
    });

    it('retains shared-ID heard fills when checking a strict-mode cancellation remedy', () => {
      const resting = { id: 'shared', side: candidate.side, price: at(95), nativeSize: 1, marketFilled: false };
      const heard = {
        id: 'shared',
        side: candidate.side,
        price: 100,
        nativeSize: 1,
        marketFilled: true,
        filled: true as const,
        stop: at(80),
      };
      const held = {
        ...book,
        policy: { kind: 'enforced' as const, bufferBps: 0, maxLoss: { kind: 'amount' as const, value: 25 } },
        orders: [],
        extraEntries: [resting, heard],
      };
      expect(enforceOpeningRisk(held, candidate, 'refuse')).toMatchObject({
        send: false,
        message: refusedWith(
          `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. Blocking entries with no readable stop loss: ${candidate.side} 1 at ${at(95)}.`,
        ),
      });
      expect(enforceOpeningRisk({ ...held, extraEntries: [heard] }, candidate, 'refuse')).toMatchObject({
        send: false,
        decision: { kind: 'cap' },
      });
      expect(enforceOpeningRisk(held, candidate, 'cap')).toMatchObject({
        send: false,
        message: checkedCancel(
          `Not sent. The resting entry ${candidate.side} 1 at ${at(95)} has no stop loss this app can read, so an entry may fill after the trade has closed, with no stop to close it. Cancel it.`,
        ),
      });
      expect(enforceOpeningRisk({ ...held, extraEntries: [heard] }, candidate, 'cap')).toMatchObject({ send: true });
    });

    it('does not promise cancellation when the requested size still refuses in refuse mode', () => {
      const held = { ...book, plannedStops: undefined };
      const opening = {
        ...candidate,
        legs: [{ price: 100, nativeSize: 100, marketFilled: true }],
        attachedStop: at(60),
      };
      expect(enforceOpeningRisk(held, opening, 'refuse')).toMatchObject({
        send: false,
        message: refusedWith(
          `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. Blocking entries with no readable stop loss: ${candidate.side} 1 at ${at(95)}.`,
        ),
      });
      expect(enforceOpeningRisk({ ...held, orders: [] }, opening, 'refuse')).toMatchObject({
        send: false,
        decision: { kind: 'cap' },
      });
      expect(enforceOpeningRisk(held, opening, 'cap')).toMatchObject({
        send: false,
        message: checkedCancel(
          `Not sent. The resting entry ${candidate.side} 1 at ${at(95)} has no stop loss this app can read, so an entry may fill after the trade has closed, with no stop to close it. Cancel it.`,
        ),
      });
    });

    it('checks null-stop unread blockers against the requested gate mode', () => {
      const opening = {
        ...candidate,
        legs: [{ price: 100, nativeSize: 100, marketFilled: true }],
        attachedStop: at(60),
      };
      const reserved = {
        id: entry.id,
        side: candidate.side,
        price: at(95),
        nativeSize: 1,
        marketFilled: false,
        stop: null,
        bracketUnread: true as const,
      };
      for (const held of [
        { ...book, bracketStopOf: () => null, bracketUnreadOf: () => true },
        { ...book, orders: [], extraEntries: [reserved] },
      ]) {
        expect(enforceOpeningRisk(held, opening, 'refuse')).toMatchObject({
          send: false,
          decision: { kind: 'refuse', reason: 'beyondLastStop' },
          message: refusedWith(
            `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. Blocking entries with no readable stop loss: ${candidate.side} 1 at ${at(95)}.`,
          ),
        });
        expect(enforceOpeningRisk({ ...held, orders: [], extraEntries: [] }, opening, 'refuse')).toMatchObject({
          send: false,
          decision: { kind: 'cap' },
        });
        expect(enforceOpeningRisk(held, opening, 'cap')).toMatchObject({
          send: false,
          message: checkedCancel(
            `Not sent. The resting entry ${candidate.side} 1 at ${at(95)} has no stop loss this app can read, so an entry may fill after the trade has closed, with no stop to close it. Cancel it.`,
          ),
        });
      }
    });

    it('does not erase possible unheard fills when offering cancellation', () => {
      const worstFill = { price: 100, marketFilled: true };
      const resting = { id: entry.id, side: candidate.side, price: at(95), nativeSize: 1, marketFilled: false };
      for (const held of [
        { ...book, worstFillOf: () => worstFill },
        { ...book, orders: [], extraEntries: [{ ...resting, worstFill }] },
        { ...book, orders: [], extraEntries: [resting, { ...resting, price: at(94), worstFill }] },
      ]) {
        for (const mode of ['cap', 'refuse'] as const) {
          const labels =
            held.extraEntries?.length === 2
              ? `${candidate.side} 1 at ${at(95)} and ${candidate.side} 1 at ${at(94)}`
              : `${candidate.side} 1 at ${at(95)}`;
          expect(enforceOpeningRisk(held, candidate, mode)).toMatchObject({
            send: false,
            message: refusedWith(
              `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. Blocking entries with no readable stop loss: ${labels}.`,
            ),
          });
        }
      }
    });

    it('does not publish cancellation metadata that erases possible fills', () => {
      const worstFill = { price: 100, marketFilled: true };
      const resting = { id: entry.id, side: candidate.side, price: at(95), nativeSize: 1, marketFilled: false };
      for (const held of [
        { ...book, worstFillOf: () => worstFill },
        { ...book, orders: [], extraEntries: [{ ...resting, worstFill }] },
        { ...book, orders: [], extraEntries: [resting, { ...resting, price: at(94), worstFill }] },
        { ...book, orders: [], extraEntries: [resting, { ...resting, price: 100, marketFilled: true }] },
      ]) {
        expect(decideEnforcedRisk(held, candidate)).not.toHaveProperty('unknownBracketEntries');
        for (const mode of ['cap', 'refuse'] as const) {
          const outcome = enforceOpeningRisk(held, candidate, mode);
          expect(outcome).toMatchObject({ send: false, decision: { kind: 'refuse', reason: 'beyondLastStop' } });
          expect(outcome.decision).not.toHaveProperty('unknownBracketEntries');
          expect(outcome).toMatchObject({
            messageInfo: {
              params: { why: { kind: 'unboundedTrade', params: { preceding: { kind: 'openingUnreadBlockers' } } } },
            },
          });
        }
      }
    });

    it('publishes cancellation metadata only when the requested gate mode can send', () => {
      const opening = {
        ...candidate,
        legs: [{ price: 100, nativeSize: 100, marketFilled: true }],
        attachedStop: at(60),
      };
      const reserved = {
        id: entry.id,
        side: candidate.side,
        price: at(95),
        nativeSize: 1,
        marketFilled: false,
        stop: null,
        bracketUnread: true as const,
      };
      for (const held of [book, { ...book, orders: [], extraEntries: [reserved] }]) {
        expect(enforceOpeningRisk(held, opening, 'refuse').decision).not.toHaveProperty('unknownBracketEntries');
        expect(enforceOpeningRisk(held, opening, 'cap').decision).toMatchObject({
          unknownBracketEntries: [{ orderId: entry.id }],
        });
      }
    });

    it('names the entries in the decision when flat-book advice offers a verified cancellation', () => {
      // Advice property seed 483001 run 0: only the listed-world cap clears the refusal once the entry is cancelled.
      const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 1 } };
      const unread = limitEntry(side, at(85), 1, { id: 'unread' });
      const held = enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 30 },
        plannedStops: { [key]: at(90) },
        farthestBrackets: { [key]: at(80) },
        orders: [stopOrder(side, at(90), 0, { id: 'stop' }), unread],
      });
      const opening = { ...candidate, legs: [{ price: 100, nativeSize: 2, marketFilled: true }], attachedStop: at(80) };
      const cancelled = { ...held, orders: held.orders.filter((order) => order.id !== unread.id) };
      expect(enforceOpeningRisk(held, opening, 'cap')).toMatchObject({
        send: false,
        message: expect.stringMatching(/Cancel it\.$/),
        decision: { reason: 'beyondLastStop', unknownBracketEntries: [{ orderId: 'unread' }] },
      });
      expect(enforceOpeningRisk(cancelled, opening, 'cap')).toMatchObject({ send: true, nativeSize: 1 });
      const strict = enforceOpeningRisk(held, opening, 'refuse');
      expect(strict).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
      expect(strict.decision).not.toHaveProperty('unknownBracketEntries');
      expect(strict.send ? '' : strict.message).not.toMatch(/Cancel/);
      expect(enforceOpeningRisk(cancelled, opening, 'refuse')).toMatchObject({ send: false });
    });

    it('never offers to cancel an anonymous reservation (PR #4245 review K)', () => {
      const anonymous = { side: candidate.side, price: at(91), nativeSize: 2, marketFilled: false };
      const ladder = {
        side: candidate.side,
        legs: [98, 96, 94].map((price) => ({ price: at(price), nativeSize: 1, marketFilled: false })),
        attachedStop: at(80),
      };
      for (const orders of [[], [limitEntry(side, at(93), 0.5, { id: 'r', stopLoss: at(70) })]]) {
        const held = enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.5, price: 1 } },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 30 },
          farthestBrackets: { [key]: at(70) },
          orders,
          extraEntries: [anonymous],
        });
        for (const mode of ['cap', 'refuse'] as const) {
          const outcome = enforceOpeningRisk(held, ladder, mode);
          if (outcome.send) throw new Error('expected refusal');
          expect(outcome.message).not.toMatch(/Cancel|cancel (it|them)/);
          const named = outcome.decision.kind === 'refuse' ? outcome.decision.unknownBracketEntries : undefined;
          expect(named?.some((entry) => entry.orderId === undefined && !entry.filled) ?? false).toBe(false);
        }
      }
    });

    it('keeps the heard-fill wait on a closer entry-stop amend beside unread entries (PR #4245 review I)', () => {
      const rows = [
        limitEntry(side, at(87), 1, { id: 'r0' }),
        limitEntry(side, at(99), 1, { id: 'r1' }),
        limitEntry(side, at(93), 0.5, { id: 'r2' }),
      ];
      const heard = {
        id: 'x0',
        side: candidate.side,
        price: 100,
        nativeSize: 1,
        marketFilled: true,
        filled: true as const,
      };
      const held = {
        ...enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, takerFee: 0 },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 100 },
          farthestBrackets: { [key]: at(73) },
          orders: rows,
          extraEntries: [heard],
        }),
        bracketUnreadOf: (order: { id: string }) => order.id === 'r0',
      };
      const amend = (book: EnforcedRiskBook, orderId: string, toStop: number) =>
        decideEntryStopAmend(
          book,
          {
            ...book,
            orders: book.orders.map((order) => (order.id === orderId ? { ...order, stopLoss: toStop } : order)),
          },
          side,
          { orderId, fromStop: at(73), toStop },
        );
      const moves = [
        ['r1', at(98)],
        ['r2', at(92)],
        ['r0', at(80)],
      ] as const;
      for (const [orderId, toStop] of moves) {
        expect(amend(held, orderId, toStop)).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          message: expect.stringContaining('not in the position yet'),
        });
        // Controls, as on master: no heard fill, or the fill already held, allows the closer move.
        expect(amend({ ...held, extraEntries: [] }, orderId, toStop)).toEqual({ kind: 'allow' });
        const absorbed = {
          ...held,
          extraEntries: [],
          positions: [openPosition(side, 1, 100, { ...LINEAR_BTCUSDT, takerFee: 0 })],
        };
        expect(amend(absorbed, orderId, toStop)).toEqual({ kind: 'allow' });
      }
    });

    it('keeps flat-book metadata to the cancellation its message offers (PR #4245 reviews C and D)', () => {
      const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.1, price: 1 } };
      const flat = (over: Parameters<typeof enforcedRiskBook>[0]) =>
        enforcedRiskBook({ market, bufferBps: 0, referencePrice: 100, ...over });
      const fill = (price: number) => ({ price: at(price), marketFilled: true });
      const refusedConsistently = (held: EnforcedRiskBook, opening: EnforcedRiskCandidate) => {
        for (const mode of ['cap', 'refuse'] as const) {
          const outcome = enforceOpeningRisk(held, opening, mode);
          if (outcome.send) throw new Error('expected refusal');
          const named = outcome.decision.kind === 'refuse' ? outcome.decision.unknownBracketEntries : undefined;
          if (named?.some((item) => !item.filled)) expect(outcome.message).toMatch(/Cancel|cancel it/);
        }
      };
      // Review C, C1: only the candidate's bracket strands the entry; its possible fill survives a cancel.
      const c1 = {
        ...flat({
          maxLoss: { kind: 'amount', value: 150 },
          plannedStops: { [key]: at(88) },
          farthestBrackets: { [key]: at(80) },
          orders: [stopOrder(side, at(85), 0, { id: 'stop' }), limitEntry(side, at(88), 1, { id: 'r1' })],
        }),
        worstFillOf: (order: { id: string }) => (order.id === 'r1' ? fill(90) : undefined),
      };
      const c1Opening = { ...limitBuy(at(101), 2, { attachedStop: at(92) }), side: candidate.side };
      refusedConsistently(c1, c1Opening);
      expect(enforceOpeningRisk(c1, c1Opening, 'cap').decision).not.toHaveProperty('unknownBracketEntries');
      // Review C, C2: refuse-mode metadata whose cancel only caps.
      const c2 = {
        ...flat({
          maxLoss: { kind: 'amount', value: 50 },
          farthestBrackets: { [key]: at(75) },
          orders: [stopOrder(side, at(85), 0, { id: 'stop' }), limitEntry(side, at(88), 0.5, { id: 'r0' })],
          extraEntries: [
            {
              id: 'x0',
              side: candidate.side,
              price: at(93),
              nativeSize: 1,
              marketFilled: false,
              stop: at(80),
              worstFill: fill(100),
            },
          ],
        }),
        bracketStopOf: (order: { id: string }) => (order.id === 'r0' ? null : undefined),
        bracketUnreadOf: (order: { id: string }) => order.id === 'r0',
      };
      const ladder = {
        side: candidate.side,
        legs: [97, 96, 95].map((price) => ({ price: at(price), nativeSize: 1, marketFilled: false })),
        attachedStop: at(92),
      };
      refusedConsistently(c2, ladder);
      expect(enforceOpeningRisk(c2, ladder, 'refuse').decision).not.toHaveProperty('unknownBracketEntries');
      // Review D, finding 1: the unread entry flattens the trade rather than being stranded itself.
      const d1 = {
        ...flat({
          maxLoss: { kind: 'amount', value: 100 },
          farthestBrackets: { [key]: at(80) },
          orders: [
            stopOrder(side, at(88), 0, { id: 'stop' }),
            limitEntry(side, at(95), 0.5, { id: 'a', stopLoss: at(80) }),
            limitEntry(side, at(94), 1, { id: 'b' }),
          ],
          extraEntries: [
            {
              id: 'x0',
              side: candidate.side,
              price: at(100),
              nativeSize: 0.5,
              marketFilled: false,
              stop: null,
              bracketUnread: true,
            },
          ],
        }),
        bracketStopOf: (order: { id: string }) => (order.id === 'a' ? null : order.id === 'b' ? at(80) : undefined),
        worstFillOf: (order: { id: string }) => (order.id === 'b' ? fill(96) : undefined),
      };
      refusedConsistently(d1, long ? marketBuy(100, 6) : marketSell(100, 6));
      // Review D, finding 2: an in-flight market send or heard fill keeps master's wait advice.
      for (const [waiting, text] of [
        [{ marketFilled: true }, 'an order is still pending; retry once its outcome arrives.'],
        [
          { marketFilled: true, filled: true as const },
          'a fill is waiting for the position to update; retry once it does.',
        ],
      ] as const) {
        const held = {
          ...book,
          extraEntries: [{ id: 'm', side: candidate.side, price: 100, nativeSize: 1, stop: null, ...waiting }],
        };
        for (const mode of ['cap', 'refuse'] as const) {
          expect(enforceOpeningRisk(held, candidate, mode)).toMatchObject({
            send: false,
            message: expect.stringContaining(text),
          });
        }
      }
    });

    it('names only a verified cancellation when flat-book advice offers none (PR #4245 reviews)', () => {
      const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.5, price: 1 } };
      const flat = (over: Parameters<typeof enforcedRiskBook>[0]) =>
        enforcedRiskBook({ market, bufferBps: 0, referencePrice: 100, ...over });
      const extra = (id: string, price: number, nativeSize: number) => ({
        id,
        side: candidate.side,
        price: at(price),
        nativeSize,
        marketFilled: false,
      });
      // Review B, repro 1: the walk's recheck cancelled r0 and r1 while its metadata named r0 and x0.
      const r0 = limitEntry(side, at(92), 0.5, { id: 'r0' });
      const r1 = limitEntry(side, at(92), 2, { id: 'r1', stopLoss: at(80) });
      const mixed = {
        ...flat({
          maxLoss: { kind: 'amount', value: 50 },
          farthestBrackets: { [key]: at(80) },
          orders: [r0, r1, stopOrder(side, at(88), 1, { id: 'vs' })],
          extraEntries: [extra('x0', 93, 1)],
        }),
        bracketStopOf: (order: { id: string }) => (order.id === 'r1' ? null : undefined),
      };
      const limitOpening = { ...limitBuy(at(99), 1, { attachedStop: at(90) }), side: candidate.side };
      for (const mode of ['cap', 'refuse'] as const) {
        const outcome = enforceOpeningRisk(mixed, limitOpening, mode);
        expect(outcome.send).toBe(false);
        const named = new Set(
          outcome.decision.kind === 'refuse'
            ? (outcome.decision.unknownBracketEntries ?? []).map((e) => e.orderId)
            : [],
        );
        if (named.size > 0) {
          const cancelled = {
            ...mixed,
            orders: mixed.orders.filter((order) => !named.has(order.id)),
            extraEntries: mixed.extraEntries?.filter((entry) => !named.has(entry.id)),
          };
          expect(enforceOpeningRisk(cancelled, limitOpening, mode).send).toBe(true);
        }
      }
      // Review A, 1a: a row already cancelling is never the metadata; the actionable extra is.
      const cancelling = flat({
        maxLoss: { kind: 'amount', value: 150 },
        plannedStops: { [key]: at(90) },
        farthestBrackets: { [key]: at(75) },
        orders: [
          stopOrder(side, at(90), 0, { id: 'stop' }),
          limitEntry(side, at(95), 2, { id: 'r1', status: OrderStatus.Canceling }),
        ],
        extraEntries: [{ ...extra('x0', 100, 2), price: 100 }],
      });
      for (const mode of ['cap', 'refuse'] as const) {
        expect(enforceOpeningRisk(cancelling, candidate, mode)).toMatchObject({
          send: false,
          message: checkedCancel(
            `Not sent. Cancel the resting entry ${candidate.side} 2 at 100, then retry this order.`,
          ),
          decision: { unknownBracketEntries: [{ orderId: 'x0' }] },
        });
        expect(enforceOpeningRisk({ ...cancelling, extraEntries: [] }, candidate, mode)).toMatchObject({
          send: true,
          nativeSize: 1,
        });
      }
      // Review A, 2: refuse mode keeps the wider cancellation that admits the whole order.
      const wide = flat({
        maxLoss: { kind: 'amount', value: 80 },
        farthestBrackets: { [key]: at(75) },
        orders: [stopOrder(side, at(90), 0, { id: 'stop' })],
        extraEntries: [extra('x0', 94, 1), extra('x1', 90, 1)],
      });
      const six = { ...limitBuy(at(98), 6, { attachedStop: at(90) }), side: candidate.side };
      expect(enforceOpeningRisk(wide, six, 'refuse')).toMatchObject({
        send: false,
        message: checkedCancel(
          `Not sent. Cancel the resting entries ${candidate.side} 1 at ${at(94)} and ${candidate.side} 1 at ${at(90)}, then retry this order.`,
        ),
        decision: { unknownBracketEntries: [{ orderId: 'x0' }, { orderId: 'x1' }] },
      });
      expect(enforceOpeningRisk({ ...wide, extraEntries: [] }, six, 'refuse')).toMatchObject({
        send: true,
        nativeSize: 6,
      });
    });

    it('keeps heard-fill reconciliation metadata and its wait advice', () => {
      const held = {
        ...book,
        orders: [],
        plannedStops: undefined,
        policy: { kind: 'enforced' as const, bufferBps: 0, maxLoss: { kind: 'amount' as const, value: 10 } },
        extraEntries: [
          {
            id: 'first',
            side: candidate.side,
            price: at(85),
            nativeSize: 1.4,
            marketFilled: false,
            filled: true as const,
          },
          {
            id: 'second',
            side: candidate.side,
            price: at(89),
            nativeSize: 0.8,
            marketFilled: false,
            filled: true as const,
          },
        ],
      };
      const opening = {
        ...candidate,
        legs: [{ price: 100, nativeSize: 2.1, marketFilled: true }],
        attachedStop: at(78),
      };
      for (const mode of ['cap', 'refuse'] as const) {
        expect(enforceOpeningRisk(held, opening, mode)).toMatchObject({
          send: false,
          decision: {
            unknownBracketEntries: [
              { orderId: 'first', filled: true },
              { orderId: 'second', filled: true },
            ],
          },
          // Master's checked advice reports the candidate's remaining size limit before reconciliation.
          message: refusedWith(
            `Not sent. Only 0.454 fits within the max loss. The fills ${candidate.side} 1.4 at ${at(85)} and ${candidate.side} 0.8 at ${at(89)}, not in the position yet, have no stop loss this app can read, so an entry may fill after the trade has closed, with no stop to close it. Retry when the position updates.`,
          ),
        });
      }
    });

    it('offers the checked cancellation when whole-position cancellation metadata is withheld', () => {
      const held = {
        ...book,
        ctx: { ...book.ctx, market: { ...book.ctx.market, precision: { price: 0.01, amount: 0.1 } } },
        policy: { kind: 'enforced' as const, bufferBps: 5, maxLoss: { kind: 'amount' as const, value: 69 } },
        lotStep: 0.1,
        positions: [openPosition(long ? PositionSide.Short : PositionSide.Long, 0.7, 100)],
        plannedStops: {},
        farthestBrackets: { [key]: at(69) },
        orders: [stopOrder(side, at(73), 1.6)],
        extraEntries: [
          { id: 'none', side: candidate.side, price: at(90), nativeSize: 0.1, marketFilled: false, stop: null },
          {
            id: 'unread',
            side: candidate.side,
            price: at(94),
            nativeSize: 0.1,
            marketFilled: false,
            knownStops: [at(81)],
          },
        ],
      };
      const opening = {
        side: candidate.side,
        legs: [{ price: at(101), nativeSize: 2.1, marketFilled: false }],
        attachedStop: at(76),
      };
      const outcome = enforceOpeningRisk(held, opening, 'refuse');
      expect(outcome).toMatchObject({ send: false, decision: { unknownBracketEntries: [{ orderId: 'unread' }] } });
      if (outcome.send) throw new Error('expected refusal');
      expect(outcome.message).toContain(`The resting entry ${candidate.side} 0.1 at ${at(94)} has no stop loss`);
      expect(outcome.message).toContain('Cancel it.');
      const cancelled = { ...held, extraEntries: held.extraEntries.filter((item) => item.id !== 'unread') };
      expect(enforceOpeningRisk(cancelled, opening, 'refuse')).toMatchObject({ send: true, nativeSize: 2.1 });
    });

    it('keeps valid cancellation beside readable possible-fill protection', () => {
      const resting = { id: 'shared', side: candidate.side, price: at(95), nativeSize: 1, marketFilled: false };
      const protectedFill = {
        ...resting,
        price: at(94),
        stop: at(80),
        worstFill: { price: at(94), marketFilled: true },
      };
      const held = { ...book, orders: [], extraEntries: [resting, protectedFill] };
      for (const mode of ['cap', 'refuse'] as const) {
        expect(enforceOpeningRisk(held, candidate, mode)).toMatchObject({
          send: false,
          message: checkedCancel(
            `Not sent. The resting entry ${candidate.side} 1 at ${at(95)} has no stop loss this app can read, so an entry may fill after the trade has closed, with no stop to close it. Cancel it.`,
          ),
        });
        expect(enforceOpeningRisk({ ...held, extraEntries: [protectedFill] }, candidate, mode)).toMatchObject({
          send: true,
        });
      }
    });

    it('does not cancel away possible fills in the general known-bracket advice fallback', () => {
      const known = limitEntry(side, at(85), 1, { id: 'known', stopLoss: at(88) });
      const reserved = {
        id: known.id,
        side: candidate.side,
        price: known.price,
        nativeSize: 1,
        marketFilled: false,
        stop: at(88),
      };
      const baseline = {
        ...book,
        policy: { kind: 'enforced' as const, bufferBps: 0, maxLoss: { kind: 'amount' as const, value: 10 } },
      };
      const possibleFill = { price: 100, marketFilled: true };
      for (const held of [
        { ...baseline, orders: [known], worstFillOf: () => possibleFill },
        { ...baseline, orders: [], extraEntries: [{ ...reserved, worstFill: possibleFill }] },
      ]) {
        for (const mode of ['cap', 'refuse'] as const) {
          const outcome = enforceOpeningRisk(held, candidate, mode);
          expect(outcome).toMatchObject({
            send: false,
            message: refusedWith(
              'Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it.',
            ),
          });
          expect(outcome.decision).not.toHaveProperty('unknownBracketEntries');
          // A real cancellation leaves the possible fill; that fill alone already exceeds the limit.
          const retained = {
            ...baseline,
            orders: [],
            extraEntries: [{ ...reserved, price: 100, filled: true as const }],
          };
          expect(enforceOpeningRisk(retained, candidate, mode)).toMatchObject({
            send: false,
            decision: { reason: 'overRisked', committedLoss: 12, maxLoss: 10 },
          });
        }
      }
      for (const unfilled of [
        { ...baseline, orders: [known] },
        { ...baseline, orders: [], extraEntries: [reserved] },
      ]) {
        for (const mode of ['cap', 'refuse'] as const) {
          expect(enforceOpeningRisk(unfilled, candidate, mode)).toMatchObject({
            send: false,
            message: checkedCancel(
              `Not sent. Cancel the resting entry ${candidate.side} 1 at ${at(85)}, then retry this order.`,
            ),
            decision: { unknownBracketEntries: [{ orderId: known.id }] },
          });
          expect(enforceOpeningRisk({ ...unfilled, orders: [], extraEntries: [] }, candidate, mode)).toMatchObject({
            send: true,
          });
        }
      }
    });

    it('keeps blocker metadata distinct from verified cancellation advice', () => {
      const opening = {
        ...candidate,
        legs: [{ price: 100, nativeSize: 100, marketFilled: true }],
        attachedStop: at(60),
      };
      const outcome = enforceOpeningRisk(book, opening, 'refuse');
      const entryInfo = { orderId: entry.id, side: candidate.side, price: at(95), nativeSize: 1 };
      expect(JSON.parse(JSON.stringify(outcome))).toMatchObject({
        send: false,
        messageInfo: {
          kind: 'openingRefused',
          params: {
            closing: 'none',
            why: {
              kind: 'unboundedTrade',
              params: { preceding: { kind: 'openingUnreadBlockers', params: { entries: [entryInfo] } } },
            },
          },
        },
      });
      // capped, cancelling it admits the order: that checked cancel is the one instruction, with no warning after it
      expect(enforceOpeningRisk(book, opening, 'cap')).toMatchObject({
        send: false,
        messageInfo: {
          kind: 'openingRefused',
          params: {
            closing: 'none',
            why: { kind: 'riskReason', params: { reason: 'beyondLastStop', entries: [entryInfo] } },
          },
        },
      });
    });

    it('does not treat a flat-cancelled position stop as surviving entry protection', () => {
      const scopedStop = stopOrder(side, at(80), 0, { extra: { stopScope: 'position' } });
      expect(enforceOpeningRisk({ ...book, orders: [entry, scopedStop] }, candidate, 'cap')).toMatchObject({
        send: false,
        decision: { reason: 'beyondLastStop' },
      });
      expect(
        enforceOpeningRisk({ ...book, orders: [{ ...entry, stopLoss: at(80) }, scopedStop] }, candidate, 'cap'),
      ).toMatchObject({ send: true });
      const standalone = { ...scopedStop, extra: { stopScope: 'standalone' as const } };
      expect(enforceOpeningRisk({ ...book, orders: [entry, standalone] }, candidate, 'cap')).toMatchObject({
        send: true,
      });
    });

    it('admits an unread entry covered by a surviving venue stop', () => {
      const covered = { ...book, orders: [entry, stopOrder(side, at(80))] };
      expect(enforceOpeningRisk(covered, candidate, 'cap')).toMatchObject({ send: true, nativeSize: 1 });
    });

    it('keeps a zero remainder and a reduce-only close out of opening risk', () => {
      const empty = { ...book, orders: [{ ...entry, amount: 0, remaining: 0 }] };
      expect(enforceOpeningRisk(empty, candidate, 'cap')).toMatchObject({ send: true, nativeSize: 1 });
      expect(enforceOpeningRisk(book, { ...candidate, reduceOnly: true }, 'cap')).toMatchObject({ send: true });
    });
  });
}

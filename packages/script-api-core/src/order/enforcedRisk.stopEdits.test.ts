import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskWorkingEntry } from './enforcedRisk';

import { describe, expect, it } from 'vitest';
import { OrderSide, OrderStatus, OrderStopScope } from '@tealstreet/safe-cex/src/types';
import {
  type EnforcedRiskBook,
  decideEnforcedRisk,
  decideEntryStopAmend,
  decideOpeningAmend,
  decideStopEdit,
  enforceOpeningRisk,
  maxLossStopPrice,
  readEnforcedRiskBudget,
  readEnforcedRiskVenueFloor,
} from './enforcedRisk';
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
import { NO_RESERVATIONS, reserveSend, withReservations } from './enforcedRiskReservations';
import {
  LONG,
  SHORT,
  unboundedWarning,
  decide,
  editStop,
  seededRandom,
  type VenueStop,
  type VenueEntry,
  type VenueLot,
  orderings,
  walkVenue,
  market,
  record,
  followAdvice,
  type Reservation504,
  reservedEntries,
  type VenuePart,
  reservationWorlds,
} from './enforcedRisk.testHelpers';

// Up to 18 decisions per test took 3.1-3.6 s on CI, so the default 5 s Vitest timeout is too close under load.
const DRAG_FRAME_TEST_TIMEOUT_MS = 30_000;

// Wall-clock drag-frame bounds fail whenever the CI runner is loaded (788 ms at load 30), so CI bounds counted work:
// remaining-size reads grow with every world and walk, market reads with every price. The heaviest decision makes
// 28,056 and 313,243 (170 ms unloaded). Listing fills a stop flattens only in part (TEAL-559) reads the market most,
// 650,195 times in 58 ms; DRAG_FRAME_TIMING=1 also asserts the 500 ms frame.
const DRAG_FRAME_REMAINING_READS = 40_000;

const DRAG_FRAME_MARKET_READS = 900_000;

const withinDragFrame = <B extends EnforcedRiskBook>(book: B, run: (counted: B) => unknown) => {
  let remainingReads = 0;
  let marketReads = 0;
  const market = new Proxy(book.ctx.market, {
    get: (target, key, receiver) => {
      marketReads += 1;
      return Reflect.get(target, key, receiver);
    },
  });
  const counted = {
    ...book,
    ctx: { ...book.ctx, market },
    nativeRemaining: (order: Order) => {
      remainingReads += 1;
      return book.nativeRemaining(order);
    },
  };
  const started = performance.now();
  const decision = run(counted);
  if (process.env.DRAG_FRAME_TIMING === '1') expect(performance.now() - started).toBeLessThan(500);
  expect(remainingReads).toBeLessThan(DRAG_FRAME_REMAINING_READS);
  expect(marketReads).toBeLessThan(DRAG_FRAME_MARKET_READS);
  expect(decision).toEqual(run(book));
};

describe("Luke's review (TEAL-485)", () => {
  // long-space prices map to the side: a short mirrors the long around 100
  const sides = [
    { side: LONG, at: (x: number) => x, entrySide: OrderSide.Buy },
    { side: SHORT, at: (x: number) => 200 - x, entrySide: OrderSide.Sell },
  ] as const;

  describe('every stop edit asks the model, a move closer at the same size included', () => {
    for (const { side, at, entrySide } of sides) {
      // long 1 @ 100 stopped at 90, with a resting buy for 1 at 95 that carries no stop of its own
      const book = (stop = at(90), orders: Order[] = [limitEntry(side, at(95), 1, { id: 'entry' })]) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, market)],
          orders: [stopOrder(side, stop, 0, { id: 'stop' }), ...orders],
          farthestBrackets: record(side, at(90)),
        });
      const entry = { orderId: 'entry', side: entrySide, price: at(95), nativeSize: 1 };

      it(`${side}: Luke's example: a stop moved closer past a resting entry with no stop of its own refuses, naming it`, () => {
        // at 90 the entry fills first and the stop closes both; at 97 the stop closes the trade, then the entry fills
        expect(readEnforcedRiskBudget(book(), side)?.entriesBeyondLastStop).toBe(0);
        expect(readEnforcedRiskBudget(book(at(97)), side)?.entriesBeyondLastStop).toBe(1);
        expect(editStop(book(), side, 'stop', at(97), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'beyondLastStop',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. The resting entry ${entrySide} 1 at ${at(95)} would fill after the stops close the trade, with no stop loss to close it. Cancel it first. The nearest stop that keeps it covered is ${at(94.99)}.`,
          unknownBracketEntries: [entry],
        });
      });

      it(`${side}: in the UI it snaps one tick past the entry, never to the entry's own price`, () => {
        expect(editStop(book(), side, 'stop', at(97), 'snap')).toEqual({ kind: 'snap', price: at(94.99) });
        // a stop at the entry's own price fires on a touch and may close the trade before the entry fills
        expect(readEnforcedRiskBudget(book(at(95)), side)?.entriesBeyondLastStop).toBe(1);
        expect(readEnforcedRiskBudget(book(at(94.99)), side)?.entriesBeyondLastStop).toBe(0);
        expect(editStop(book(), side, 'stop', at(95), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
        });
        // two entries whose stops an amend removed (an unread one may carry a nearer stop, stranding the other at
        // any price): the farther one bounds the snap
        const two = {
          ...book(at(90), [
            limitEntry(side, at(95), 1, { id: 'entry' }),
            limitEntry(side, at(93), 1, { id: 'second' }),
          ]),
          bracketStopOf: () => null,
        };
        expect(readEnforcedRiskBudget(two, side)?.entriesBeyondLastStop).toBe(0);
        expect(editStop(two, side, 'stop', at(97), 'snap')).toEqual({ kind: 'snap', price: at(92.99) });
        expect(editStop(two, side, 'stop', at(97), 'refuse')).toMatchObject({
          reason: 'beyondLastStop',
          unknownBracketEntries: [entry, { orderId: 'second', side: entrySide, price: at(93), nativeSize: 1 }],
        });
      });

      it(`${side}: closer short of the entry, with the entry cancelled, or past the market still passes`, () => {
        expect(editStop(book(), side, 'stop', at(93), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book(at(90), []), side, 'stop', at(97), 'refuse')).toEqual({ kind: 'allow' });
        // an entry carrying its own stop is closed by it
        const own = book(at(90), [limitEntry(side, at(95), 1, { id: 'entry', stopLoss: at(88) })]);
        expect(editStop(own, side, 'stop', at(97), 'refuse')).toEqual({ kind: 'allow' });
        // past the market it fires at once: it closes the trade as a close does, which always goes through (TEAL-495),
        // naming the entry that may then fill without it
        // the stop left past the market leaves the entry unbounded, so the trade's warning follows the close's
        const closeWarning = `Past the market this stop fires at once. The resting entry ${entrySide} 1 at ${at(95)} may then fill without it. Cancel it if the trade is done.`;
        expect(editStop(book(), side, 'stop', at(101), 'refuse')).toEqual({
          kind: 'allow',
          warning: {
            messageInfo: {
              kind: 'unboundedTrade',
              params: { entries: [entry], preceding: { kind: 'stopCloseWarning', params: { entries: [entry] } } },
            },
            message: `${closeWarning} ${unboundedWarning([entry]).message}`,
            entries: [entry],
          },
        });
        // with nothing resting nothing can reopen the trade
        expect(editStop(book(at(90), []), side, 'stop', at(101), 'refuse')).toEqual({ kind: 'allow' });
      });

      it(`${side}: a larger stop moved closer is asked too`, () => {
        // the only stop, sized for both lots at 90; made larger and moved to 97 it closes the 1 held, and the entry
        // fills after
        const sized = {
          ...book(),
          orders: [stopOrder(side, at(90), 2, { id: 'sized' }), limitEntry(side, at(95), 1, { id: 'entry' })],
        };
        expect(readEnforcedRiskBudget(sized, side)?.entriesBeyondLastStop).toBe(0);
        expect(
          decideStopEdit(
            sized,
            side,
            {
              orderId: 'sized',
              fromPrice: at(90),
              toPrice: at(97),
              fromNativeSize: 2,
              toNativeSize: 3,
              reduceOnly: true,
            },
            'refuse',
          ),
        ).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop', unknownBracketEntries: [entry] });
      });

      it(`${side}: an entry's stop moved closer that leaves another entry past it refuses, naming that entry`, () => {
        // stopped at 80; entry a at 95 carries its stop at 85, entry b at 90 has none this app can read (record 80)
        const amendBook = (stopLoss: number) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(80), 0, { id: 'stop' }),
              limitEntry(side, at(95), 1, { id: 'a', stopLoss: at(stopLoss) }),
              limitEntry(side, at(90), 1, { id: 'b' }),
            ],
            farthestBrackets: record(side, at(80)),
          });
        // at 92, a's stop may replace the position's and close the trade before b fills at 90
        expect(decideEntryStopAmend(amendBook(85), amendBook(92), side, { fromStop: at(85), toStop: at(92) })).toEqual({
          kind: 'refuse',
          reason: 'beyondLastStop',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Entry's stop loss not moved. The resting entry ${entrySide} 1 at ${at(90)} would fill after the stops close the trade, with no stop loss to close it. Cancel it first.`,
          unknownBracketEntries: [{ orderId: 'b', side: entrySide, price: at(90), nativeSize: 1 }],
        });
        // at 89, b fills first
        expect(decideEntryStopAmend(amendBook(85), amendBook(89), side, { fromStop: at(85), toStop: at(89) })).toEqual({
          kind: 'allow',
        });
      });

      it(`${side}: a tightening that strands no entry the old stop did not already strand passes`, () => {
        // the buy at 85 is already past the stop at 90 (its stop unread, at most the record): moving the stop to 97
        // leaves it exactly as exposed as before
        const stranded = book(at(90), [limitEntry(side, at(85), 1, { id: 'far' })]);
        expect(readEnforcedRiskBudget(stranded, side)?.entriesBeyondLastStop).toBe(1);
        // admitted, and still named as unbounded
        const far = unboundedWarning([{ orderId: 'far', side: entrySide, price: at(85), nativeSize: 1 }]);
        expect(editStop(stranded, side, 'stop', at(97), 'refuse')).toEqual({ kind: 'allow', warning: far });
        expect(editStop(stranded, side, 'stop', at(92), 'snap')).toEqual({ kind: 'allow', warning: far });
        // with the buy at 95 beside it, only that one is newly stranded: it alone is named, and the snap clears it
        const both = book(at(90), [
          limitEntry(side, at(85), 1, { id: 'far' }),
          limitEntry(side, at(95), 1, { id: 'entry' }),
        ]);
        expect(editStop(both, side, 'stop', at(97), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'beyondLastStop',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. The resting entry ${entrySide} 1 at ${at(95)} would fill after the stops close the trade, with no stop loss to close it. Cancel it first. The nearest stop that keeps it covered is ${at(94.99)}. ${far.message}`,
          unknownBracketEntries: [entry],
          warning: far,
        });
        expect(editStop(both, side, 'stop', at(97), 'snap')).toEqual({ kind: 'snap', price: at(94.99), warning: far });
      });

      it(`${side}: an entry's stop moved closer passes where every entry it leaves past the stops was already past them`, () => {
        // stopped at 90; entry a at 95 carries its stop at 85; entry c at 75 has none this app can read (record 85),
        // so it is past the last stop before and after the amend
        const amendBook = (stopLoss: number) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(90), 0, { id: 'stop' }),
              limitEntry(side, at(95), 1, { id: 'a', stopLoss: at(stopLoss) }),
              limitEntry(side, at(75), 1, { id: 'c' }),
            ],
            farthestBrackets: record(side, at(85)),
          });
        expect(readEnforcedRiskBudget(amendBook(85), side)?.entriesBeyondLastStop).toBe(1);
        expect(decideEntryStopAmend(amendBook(85), amendBook(87), side, { fromStop: at(85), toStop: at(87) })).toEqual({
          kind: 'allow',
        });
      });
    }
  });

  describe('a stop moved closer past a resting entry still respects the max loss when a farther stop remains', () => {
    for (const { side, at, entrySide } of sides) {
      // long 1 @ 100, whole stops at 90 and 60, a buy for 1 resting at 95 known to carry no stop, max loss 30: at 90
      // the entry fills first and the near stop closes both; at 97 the near stop closes the 1 held, then the entry
      // fills and only the stop at 60 closes it
      const book = (near: number, orders: Order[] = [limitEntry(side, at(95), 1, { id: 'entry' })]) => ({
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 30 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [stopOrder(side, near, 0, { id: 'near' }), stopOrder(side, at(60), 0, { id: 'far' }), ...orders],
        }),
        bracketStopOf: () => null,
      });
      const entry = { orderId: 'entry', side: entrySide, price: at(95), nativeSize: 1 };
      const lossAt = (near: number) => readEnforcedRiskBudget(book(near), side)?.committedLoss as number;
      const [before, past] = side === LONG ? [15.23, 38.2] : [15.27, 38.3];

      it(`${side}: moving the near stop past the entry refuses, naming it, with the nearest stop within the max loss`, () => {
        expect(lossAt(at(90))).toBeCloseTo(before, 2);
        expect(lossAt(at(97))).toBeCloseTo(past, 2);
        expect(editStop(book(at(90)), side, 'near', at(97), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(94.99),
          messageInfo: expect.any(Object),
          message: `Stop not moved: that price risks more than the max loss. The resting entry ${entrySide} 1 at ${at(95)} would fill after this stop closes the trade, and only a farther stop closes it. Cancel it first. The nearest stop within the max loss is ${at(94.99)}.`,
          unknownBracketEntries: [entry],
        });
      });

      it(`${side}: in the UI it snaps one tick past the entry, within the larger of the max loss and the loss before`, () => {
        expect(editStop(book(at(90)), side, 'near', at(97), 'snap')).toEqual({ kind: 'snap', price: at(94.99) });
        expect(lossAt(at(94.99))).toBeLessThanOrEqual(Math.max(30, before));
        // the stop at the entry's own price may fire first, and the entry then fills for the stop at 60 to close
        expect(lossAt(at(95))).toBeGreaterThan(30);
      });

      it(`${side}: a closer move short of the entry, one with the entry cancelled, or past the market passes`, () => {
        expect(editStop(book(at(90)), side, 'near', at(94), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book(at(90), []), side, 'near', at(97), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book(at(90)), side, 'near', at(101), 'refuse')).toEqual({
          kind: 'allow',
          warning: {
            messageInfo: expect.any(Object),
            message: `Past the market this stop fires at once. The resting entry ${entrySide} 1 at ${at(95)} may then fill without it. Cancel it if the trade is done.`,
            entries: [entry],
          },
        });
      });

      it(`${side}: an over-risked book may still move a stop closer that does not raise its loss`, () => {
        // with the far stop at 20 the trade already risks more than 30 on the 90 → 97 move; a move to 93 lowers it
        const deep = (near: number) => ({
          ...book(near),
          orders: [
            stopOrder(side, near, 0, { id: 'near' }),
            stopOrder(side, at(20), 0, { id: 'far' }),
            limitEntry(side, at(95), 1, { id: 'entry' }),
            limitEntry(side, at(65), 1, { id: 'deep' }),
          ],
        });
        expect(readEnforcedRiskBudget(deep(at(60)), side)?.committedLoss).toBeGreaterThan(30);
        expect(editStop(deep(at(60)), side, 'near', at(93), 'refuse')).toEqual({ kind: 'allow' });
      });
    }
  });

  describe("a stop-limit's trigger moved closer keeps its limit: it may close more there", () => {
    for (const { side, at } of sides) {
      // long 1 @ 100: a sized stop for 0.5 at 95, and a whole stop-limit triggered at 90 with its limit at 80; moved to
      // 97 it fires first and the whole position exits at 80, with no entry resting
      const book = (trigger: number) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 15 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(95), 0.5, { id: 'sized' }),
            stopOrder(side, at(trigger), 0, { id: 'whole', extra: { conditionalOrderPrice: at(80) } }),
          ],
        });
      const lossAt = (trigger: number) => readEnforcedRiskBudget(book(trigger), side)?.committedLoss as number;

      it(`${side}: refuses past the max loss, and snaps where the sized stop still fires first`, () => {
        expect(lossAt(90)).toBeLessThan(15);
        expect(lossAt(97)).toBeGreaterThan(15);
        // at the sized stop's own trigger either may fire first: the stop-limit first exits the whole position at 80
        // (review A B2, round 3)
        expect(lossAt(95)).toBeGreaterThan(15);
        expect(lossAt(94.99)).toBeLessThan(15);
        expect(editStop(book(90), side, 'whole', at(97), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(94.99),
          messageInfo: expect.any(Object),
          message: `Stop not moved: that price risks more than the max loss. The nearest stop within the max loss is ${at(94.99)}.`,
        });
        expect(editStop(book(90), side, 'whole', at(97), 'snap')).toEqual({ kind: 'snap', price: at(94.99) });
        expect(editStop(book(90), side, 'whole', at(93), 'refuse')).toEqual({ kind: 'allow' });
      });
    }
  });

  describe('the whole-position walk lets sized stops alone flatten the trade wherever a bracket may replace the full stops', () => {
    for (const { side, at } of sides) {
      // long 1 @ 100: a sized stop for 2 at 97 and a full stop at 93; a buy for 1 at `bracketed` carries its stop at 80,
      // and a buy for 1 at 96 carries none
      const book = (bracketed: number) => ({
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(97), 2, { id: 'sized' }),
            stopOrder(side, at(93), 0, { id: 'full' }),
            limitEntry(side, at(bracketed), 1, { id: 'bracketed', stopLoss: at(80) }),
            limitEntry(side, at(96), 1, { id: 'bare' }),
          ],
          farthestBrackets: record(side, at(80)),
        }),
        bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
      });
      const add = (size: number) => (side === LONG ? marketBuy(100, size) : marketSell(100, size));

      it(`${side}: the sized stops flatten the trade before the entry with none fills, whenever the bracketed one fills`, () => {
        // stricter than waiting for the bracketed fill (review A, round 3): a full stop may close the trade first and a
        // bracket replace the rest before the sized stops close it again, so the full stop at 93 is not relied on
        // TEAL-525: with the bracketed buy at 94 the venue's listed worlds are bounded (about 33), and the gate admits a
        // market add there: the budget reads what the gate decides, not the strict walk's stranded entry
        const listed = readEnforcedRiskBudget(book(94), side);
        expect(listed).toMatchObject({ entriesBeyondLastStop: 0, committedLoss: expect.closeTo(33.4, 0) });
        expect(listed?.warning).toBeUndefined();
        expect(decide(book(94), add(1))).toMatchObject({ kind: 'fits' });
        const beyond = readEnforcedRiskBudget(book(98), side);
        expect(beyond).toMatchObject({ entriesBeyondLastStop: 1, committedLoss: Infinity });
        expect(decide(book(98), add(0.01))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
        // PR #4291 reviews A and B: nor does a decision on that book call the trade unbounded. Stop edits there carry no
        // unbounded warning, and a resting opening is judged by its own walk, its refusal reading what the budget reads
        const fullTo = (price: number) => ({ orderId: 'full', fromPrice: at(93), toPrice: at(price), reduceOnly: true });
        expect(decideStopEdit(book(94), side, fullTo(92), 'refuse')).toEqual({ kind: 'allow' });
        expect(decideStopEdit(book(94), side, fullTo(94.5), 'refuse')).toEqual({ kind: 'allow' });
        const resting = { side: side === LONG ? OrderSide.Buy : OrderSide.Sell, legs: [{ price: at(99), nativeSize: 0.01, marketFilled: false }] };
        for (const candidate of [resting, { ...resting, attachedStop: at(98) }]) {
          const refused = decide(book(94), candidate);
          expect(refused).toMatchObject({ kind: 'refuse' });
          expect(refused.kind === 'refuse' && refused.warning).toBeFalsy();
          if (refused.kind === 'refuse' && refused.committedLoss !== undefined) {
            expect(refused.committedLoss).toBe(listed?.committedLoss);
          }
        }
        // outside the listing's scope (both buys' stops unread, at the record) the reading stays the strict walk's
        const unread = {
          ...book(94),
          bracketStopOf: () => undefined,
          orders: book(94).orders.map((order) => ({ ...order, stopLoss: undefined })),
        };
        expect(readEnforcedRiskBudget(unread, side)).toMatchObject({ entriesBeyondLastStop: 2, committedLoss: Infinity });
        expect(decide(unread, add(0.01))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review A: a full stop's flatten, then a bracket replacing the far stop, leaves the stopless buy unbounded`, () => {
        // long 1 @ 100, full stops at 95 and 70; a buy for 1 at 93 carries its stop at 80; a sized stop for 2 at 92; a
        // buy for 1 at 90 carries none. 95 closes the trade, 93 fills and its bracket replaces 70, 92 closes that lot
        // and the bracket goes with the position, then 90 fills with no stop
        const loose = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(95), 0, { id: 'F' }),
              stopOrder(side, at(70), 0, { id: 'G' }),
              limitEntry(side, at(93), 1, { id: 'B', stopLoss: at(80) }),
              stopOrder(side, at(92), 2, { id: 'S1' }),
              limitEntry(side, at(90), 1, { id: 'C' }),
            ],
            farthestBrackets: record(side, at(80)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'C' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(loose, side)).toMatchObject({ committedLoss: Infinity });
        expect(decide(loose, add(0.5))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review A: at the bracketed fill's own price, the entry fills first and the sized stop then flattens`, () => {
        // long 0.5 @ 100, a sized stop for 2 at 98, full stops at 80 and 75; a buy for 1 at 98 carries its stop at 78, a
        // buy for 0.5 at 95 carries none
        const tie = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 0.5, 100, market)],
            orders: [
              stopOrder(side, at(98), 2, { id: 'sized' }),
              stopOrder(side, at(80), 0, { id: 'full' }),
              stopOrder(side, at(75), 0, { id: 'far' }),
              limitEntry(side, at(98), 1, { id: 'bracketed', stopLoss: at(78) }),
              limitEntry(side, at(95), 0.5, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(78)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(tie, side)).toMatchObject({ committedLoss: Infinity });
        expect(decide(tie, add(0.1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review B: a flatten, a bracketed fill, a sized flatten, then a stopless fill is beyond`, () => {
        // long 1 @ 100, whole stops at 95 and 70, a sized stop for 2 at 92; a buy for 1 at 94 carries its stop at 80, a
        // buy for 1 at 90 carries none. 95 closes the trade, 94 fills and its stop replaces 70, 92 closes that lot and
        // the stop goes with it, then 90 fills with nothing to close it
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(95), 0, { id: 'F' }),
              stopOrder(side, at(70), 0, { id: 'G' }),
              stopOrder(side, at(92), 2, { id: 'S' }),
              limitEntry(side, at(94), 1, { id: 'B', stopLoss: at(80) }),
              limitEntry(side, at(90), 1, { id: 'C' }),
            ],
            farthestBrackets: record(side, at(80)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'C' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(book, side)).toMatchObject({ entriesBeyondLastStop: 1, committedLoss: Infinity });
        expect(decide(book, add(0.001))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });
    }
  });

  describe('refusals of a stop moved closer name a way out', () => {
    for (const { side, at } of sides) {
      const book = (orders: Order[], bufferBps?: number) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          ...(bufferBps === undefined ? {} : { bufferBps }),
          positions: [openPosition(side, 1, 100, market)],
          orders: [...orders, limitEntry(side, at(95), 1, { id: 'entry' })],
          farthestBrackets: record(side, at(90)),
        });

      it(`${side}: an invalid buffer, or a stop the walk cannot price, says to cancel the entries or close`, () => {
        const way = "Cancel this side's resting entries first, or move the stop past the market.";
        // short of the entry a stop moved closer is admitted whatever the data (rule B); across it, it is modelled
        expect(
          editStop(book([stopOrder(side, at(90), 0, { id: 'stop' })], -1), side, 'stop', at(93), 'refuse'),
        ).toEqual({ kind: 'allow' });
        expect(
          editStop(book([stopOrder(side, at(90), 0, { id: 'stop' })], -1), side, 'stop', at(96), 'refuse'),
        ).toEqual({
          kind: 'refuse',
          reason: 'invalidFeeOrBuffer',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. The market's taker fee or the safety buffer is invalid. Check the safety buffer in Trading settings. ${way}`,
        });
        // a stop-limit left on the wrong side moved closer changes nothing and passes (TEAL-493); one being cancelled is
        // no stop the walk holds
        const wrong = stopOrder(side, at(90), 0, { id: 'stop', extra: { conditionalOrderPrice: at(99) } });
        expect(editStop(book([wrong]), side, 'stop', at(93), 'refuse')).toEqual({ kind: 'allow' });
        const cancelling = stopOrder(side, at(90), 0, { id: 'stop', status: OrderStatus.Canceling });
        expect(editStop(book([cancelling]), side, 'stop', at(93), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'stopNotFound',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. That stop is not a working stop loss on this trade, so its risk cannot be measured. ${way}`,
        });
      });

      it(`${side}: over-risked, a farther edit drops the closer hint while entries rest`, () => {
        const deep = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 5 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(90), 0, { id: 'stop' }),
            limitEntry(side, at(95), 1, { id: 'entry', stopLoss: at(85) }),
          ],
          farthestBrackets: record(side, at(85)),
        });
        // past the entry's stop at 85, the whole position exits farther
        expect(editStop(deep, side, 'stop', at(84), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'overRisked',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: 'Stop not moved farther. The trade already risks more than the max loss.',
        });
      });
    }
  });

  describe('a stop moved farther never leaves part of a fully stopped trade unstopped', () => {
    for (const { side } of sides) {
      // long 0.032 @ 60000 with only a sized stop for 0.033 at 59044.25; a buy for 0.006 at 58702.5 carries its stop at
      // 58234.75: past the buy, its bracket closes what the sized stop leaves, within the max loss (TEAL-512)
      const at = (x: number) => (side === LONG ? x : 120_000 - x);
      const book = (sized: number) =>
        enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 0.032, 60_000, market)],
          orders: [
            stopOrder(side, at(sized), 0.033, { id: 'sized' }),
            limitEntry(side, at(58_702.5), 0.006, { id: 'entry', stopLoss: at(58_234.75) }),
          ],
          farthestBrackets: record(side, at(58_234.75)),
        });
      const edit = (to: number) => ({
        orderId: 'sized',
        fromPrice: at(59_044.25),
        toPrice: at(to),
        fromNativeSize: 0.033,
        toNativeSize: 0.033,
        reduceOnly: true,
      });

      it(`${side}: the entry stays covered by its bracket when the sized stop moves past it`, () => {
        expect(Number.isFinite(readEnforcedRiskBudget(book(59_044.25), side)?.committedLoss)).toBe(true);
        const after = readEnforcedRiskBudget(book(58_220.25), side);
        expect(after?.stopState).toBe('sizedLadder');
        expect(after?.committedLoss).toBeGreaterThan(0);
        expect(after?.committedLoss).toBeLessThanOrEqual(100);
        expect(decideStopEdit(book(59_044.25), side, edit(58_800), 'refuse')).toEqual({ kind: 'allow' });
      });

      it(`${side}: TEAL-491: past a bracketed entry it passes, since that bracket closes what the entry opens`, () => {
        // The strict walk and every venue world agree: the buy's bracket closes its size (or, replacing the stops,
        // the whole trade) and the sized stop
        // closes the rest, within the max loss
        expect(decideStopEdit(book(59_044.25), side, edit(58_220.25), 'refuse')).toEqual({ kind: 'allow' });
        // TEAL-525: and the budget read right after it says so, rather than unbounded (about 62 of 100). It pinned the
        // listed 62.1465 (short 62.2905) until master's TEAL-512 walk read this book bounded itself (62.23, short
        // 62.38): within the max loss, the strict reading stands, at or above the venue's
        const after = readEnforcedRiskBudget(book(58_220.25), side);
        expect(after).toMatchObject({ entriesBeyondLastStop: 0, overBy: 0 });
        expect(after?.committedLoss).toBeGreaterThanOrEqual((side === LONG ? 62.1465 : 62.2905) - 1e-4);
        expect(after?.committedLoss).toBeLessThanOrEqual(100);
        expect(after?.warning).toBeUndefined();
      });
    }
  });

  describe("an entry with no stop of its own never relies on another entry's stop: that entry may be cancelled", () => {
    for (const { side, at, entrySide } of sides) {
      // long 1 @ 100 stopped at 97, a sized stop for 0.5 at 94; a buy for 0.5 at 96 carries its stop at 85, a buy for
      // 0.5 at 93 has none: the 96 entry's stop closes the 93 lot only while the 96 entry rests
      const book = (full = at(97)) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, full, 0, { id: 'stop' }),
            stopOrder(side, at(94), 0.5, { id: 'sized' }),
            limitEntry(side, at(96), 0.5, { id: 'bracketed', stopLoss: at(85) }),
            limitEntry(side, at(93), 0.5, { id: 'bare' }),
          ],
          farthestBrackets: record(side, at(85)),
        });
      const bare = { orderId: 'bare', side: entrySide, price: at(93), nativeSize: 0.5 };

      it(`${side}: the walk and the gate read it beyond the last stop, naming it`, () => {
        expect(readEnforcedRiskBudget(book(), side)).toMatchObject({
          entriesBeyondLastStop: 1,
          committedLoss: Infinity,
        });
        expect(decide(book(), side === LONG ? marketBuy(100, 0.1) : marketSell(100, 0.1))).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [bare],
        });
        // with the stop beyond it, it is covered whatever is cancelled
        expect(readEnforcedRiskBudget(book(at(90)), side)?.entriesBeyondLastStop).toBe(0);
      });

      it(`${side}: another entry's stop at its own price does not cover it: that stop may fire first`, () => {
        // stopped at 80; a buy at 97 carries its stop at 95, which may replace the position's; a buy at `price` is
        // known to carry none
        const tie = (price: number) => ({
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(80), 0, { id: 'stop' }),
              limitEntry(side, at(97), 1, { id: 'bracketed', stopLoss: at(95) }),
              limitEntry(side, at(price), 1, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(95)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        });
        expect(readEnforcedRiskBudget(tie(95), side)?.entriesBeyondLastStop).toBe(1);
        expect(readEnforcedRiskBudget(tie(95.01), side)?.entriesBeyondLastStop).toBe(0);
      });

      it(`${side}: a stop moved closer past it refuses, naming it`, () => {
        expect(editStop(book(at(90)), side, 'stop', at(97), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [bare],
        });
      });
    }
  });

  describe('an entry is already stranded only where the old stop leaves it beyond on its own', () => {
    for (const { side, at, entrySide } of sides) {
      const C = { orderId: 'C', side: entrySide, price: at(95), nativeSize: 1 };

      it(`${side}: review A B1: a deeper bracketed entry never sets aside the stopless one the edit strands`, () => {
        // long 1 @ 100, a sized stop for 2 at 88; a buy for 1 at 95 carries no stop, a buy for 1 at 90 carries its stop
        // at 80. Before, whatever is cancelled, the sized stop or the 90 buy's own stop closes every lot; at 95 the
        // sized stop closes the 1 held and the 95 buy then fills with no stop
        const book = (orders: Order[]) => ({
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 300 },
            positions: [openPosition(side, 1, 100, market)],
            orders: [stopOrder(side, at(88), 2, { id: 'S' }), limitEntry(side, at(95), 1, { id: 'C' }), ...orders],
            farthestBrackets: record(side, at(80)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'C' ? null : undefined),
        });
        const edit = {
          orderId: 'S',
          fromPrice: at(88),
          toPrice: at(95),
          fromNativeSize: 2,
          toNativeSize: 2,
          reduceOnly: true,
        };
        const withB = book([limitEntry(side, at(90), 1, { id: 'B', stopLoss: at(80) })]);
        expect(decideStopEdit(book([]), side, edit, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [C],
        });
        expect(decideStopEdit(withB, side, edit, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [C],
        });
      });

      it(`${side}: review A B1: a later phase that strands part of two stopless entries sets aside neither`, () => {
        // long 0.5 @ 100 stopped at 97, a sized stop for 0.5 at 80; buys for 0.5 at 85 (e0) and 94 (e1) carry no stop.
        // Before, either one alone is closed by the sized stop; moved to 89 for 1.5, the sized stop closes e1's lot and
        // e0 then fills with no stop, which with e1 cancelled it did not
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 300 },
            positions: [openPosition(side, 0.5, 100, market)],
            orders: [
              stopOrder(side, at(97), 0, { id: 'stop' }),
              stopOrder(side, at(80), 0.5, { id: 'sized' }),
              limitEntry(side, at(85), 0.5, { id: 'e0' }),
              limitEntry(side, at(94), 0.5, { id: 'e1' }),
            ],
            farthestBrackets: record(side, at(97)),
          }),
          bracketStopOf: () => null,
        };
        expect(
          decideStopEdit(
            book,
            side,
            {
              orderId: 'sized',
              fromPrice: at(80),
              toPrice: at(89),
              fromNativeSize: 0.5,
              toNativeSize: 1.5,
              reduceOnly: true,
            },
            'refuse',
          ),
        ).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });
    }
  });

  describe('TEAL-494: an entry left beyond only by its unread bracket still counts where that bracket exists', () => {
    for (const { side, at, entrySide } of sides) {
      // long 1 @ 100, a whole stop at 94 and a sized stop for 2 at 80.25; a buy for 1 at 97.5 carries no stop, a buy
      // for 1 at 76.5 carries one nobody read (record 70.75). Read as absent, the 76.5 buy fills past every stop before
      // and after the edit, so it was set aside; carrying its stop, moving 94 → 99.5 lets the sized stop close the 97.5
      // buy at 80.25 instead
      const book = (orders: Order[] = [limitEntry(side, at(76.5), 1, { id: 'U' })]) => ({
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 20 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(94), 0, { id: 'stop' }),
            stopOrder(side, at(80.25), 2, { id: 'sized' }),
            limitEntry(side, at(97.5), 1, { id: 'B' }),
            ...orders,
          ],
          farthestBrackets: record(side, at(70.75)),
        }),
        bracketStopOf: (order: Order) => (order.id === 'B' ? null : undefined),
      });
      const venue = (stop: number, unreadStop?: number) => {
        const isLong = side === LONG;
        const exit = (price: number) => at(price) * (isLong ? 0.9995 : 1.0005);
        return walkVenue({
          isLong,
          fee: 0.0005,
          buffer: 0.0005,
          held: [{ size: 1, price: 100, id: 'held' }],
          stops: [
            { price: at(stop), size: 'whole', exit: exit(stop) },
            { price: at(80.25), size: 2, exit: exit(80.25) },
          ],
          entries: [
            { id: 'B', price: at(97.5), size: 1 },
            { id: 'U', price: at(76.5), size: 1, ...(unreadStop === undefined ? {} : { bracket: at(unreadStop) }) },
          ],
          mode: 'perOrder',
        }).loss;
      };
      const unread = { orderId: 'U', side: entrySide, price: at(76.5), nativeSize: 1 };

      it(`${side}: a stop moved closer that takes that world past the max loss refuses, naming it`, () => {
        expect(venue(94)).toBe(Infinity);
        expect(venue(99.5)).toBe(Infinity);
        expect(venue(94, 70.75)).toBeCloseTo(side === LONG ? 15.6 : 15.7, 1);
        expect(venue(99.5, 70.75)).toBeCloseTo(side === LONG ? 23.84 : 23.96, 1);
        expect(editStop(book(), side, 'stop', at(99.5), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(97.49),
          unknownBracketEntries: [unread],
        });
        expect(editStop(book(), side, 'stop', at(99.5), 'snap')).toMatchObject({ kind: 'snap', price: at(97.49) });
        expect(venue(97.49, 70.75)).toBeLessThan(20);
      });

      it(`${side}: cancelling it, or a closer stop crossing no entry, still passes`, () => {
        expect(editStop(book([]), side, 'stop', at(99.5), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book(), side, 'stop', at(97), 'refuse')).toMatchObject({ kind: 'allow' });
      });

      it(`${side}: a reserved entry whose bracket nobody read counts the same way`, () => {
        const reserved = {
          ...book([]),
          extraEntries: [
            {
              side: entrySide,
              price: at(76.5),
              nativeSize: 1,
              marketFilled: false,
              stop: null,
              bracketUnread: true as const,
            },
          ],
        };
        expect(editStop(reserved, side, 'stop', at(99.5), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(97.49),
          unknownBracketEntries: [{ side: entrySide, price: at(76.5), nativeSize: 1 }],
        });
      });

      it(`${side}: with the record short of its fill it can carry no bracket, and stays set aside`, () => {
        expect(
          editStop({ ...book(), farthestBrackets: record(side, at(77)) }, side, 'stop', at(99.5), 'refuse'),
        ).toMatchObject({ kind: 'allow' });
      });
    }
  });

  describe('a sized stop that closes the position to within float noise flattens the trade', () => {
    for (const { side } of sides) {
      it(`${side}: review B: 0.001 held and a 0.017 opening against a sized stop for 0.018 strand the stopless buy`, () => {
        // long 0.001 @ 60,000, a whole stop at 59,000, a sized stop for 0.018 at 59,800 and a buy for 0.01 at 59,500 known
        // to carry no stop; a market buy of 0.017 attaches its stop at 59,000, which may replace the whole stop. The
        // sized stop then closes the 0.018 held (3.5e-18 left in floats) and the buy fills with nothing to close it
        const at = (x: number) => (side === LONG ? x : 120_000 - x);
        expect(0.001 + 0.017 - 0.018).toBeGreaterThan(0);
        const book = {
          ...enforcedRiskBook({
            positions: [openPosition(side, 0.001, 60_000)],
            orders: [
              stopOrder(side, at(59_000), 0, { id: 'full' }),
              stopOrder(side, at(59_800), 0.018, { id: 'sized' }),
              limitEntry(side, at(59_500), 0.01, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(59_000)),
          }),
          bracketStopOf: () => null,
        };
        const add = {
          ...(side === LONG ? marketBuy(60_000, 0.017) : marketSell(60_000, 0.017)),
          attachedStop: at(59_000),
        };
        expect(decide(book, add)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });
      it(`${side}: a sized stop that leaves only float noise flattens the trade, so a later bracketed entry is covered`, () => {
        // long 0.001 @ 60,000, no whole stop; a buy for 0.017 at 59,900 and a buy for 0.01 at 59,500 each carry their stop
        // at 59,000, and a sized stop for 0.018 at 59,800 closes 0.001 + 0.017 (3.5e-18 left in floats). Flat there, the
        // 59,500 buy opens a new trade its own stop closes; read as still open, nothing closed it
        const at = (x: number) => (side === LONG ? x : 120_000 - x);
        const book = enforcedRiskBook({
          positions: [openPosition(side, 0.001, 60_000)],
          orders: [
            limitEntry(side, at(59_900), 0.017, { id: 'first', stopLoss: at(59_000) }),
            stopOrder(side, at(59_800), 0.018, { id: 'sized' }),
            limitEntry(side, at(59_500), 0.01, { id: 'later', stopLoss: at(59_000) }),
          ],
          farthestBrackets: record(side, at(59_000)),
        });
        const budget = readEnforcedRiskBudget(book, side);
        expect(budget?.entriesBeyondLastStop).toBe(0);
        expect(Number.isFinite(budget?.committedLoss)).toBe(true);
      });
    }
  });

  describe('a stop and an entry at the same price are walked in both orders, keeping the worse', () => {
    for (const { side, at } of sides) {
      const add = (size: number) => (side === LONG ? marketBuy(100, size) : marketSell(100, size));

      it(`${side}: review A B2: the entry may fill first, and a far-limit stop-limit at its price then closes both`, () => {
        // long 1 @ 100, a whole stop-limit triggered at 96 with its limit at 88, a whole stop at 92, a buy for 1 at 96
        // with no stop: stop first, 1 exits at 88 and 1 at 92; entry first, both exit at 88
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(96), 0, { id: 'stopLimit', extra: { conditionalOrderPrice: at(88) } }),
              stopOrder(side, at(92), 0, { id: 'stop' }),
              limitEntry(side, at(96), 1, { id: 'bare' }),
            ],
          }),
          bracketStopOf: () => null,
        };
        // 12 + 8 at the limit, the entry's fee and both exits' fees
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeCloseTo(20 + 0.0005 * (at(96) + 2 * at(88)), 6);
        expect(decide(book, add(0.1))).toMatchObject({ kind: 'refuse' });
        // the tie still covers nothing: the stop may fire first, so the buy is beyond the stop-limit at its price
        expect(readEnforcedRiskBudget(book, side)?.entriesBeyondLastStop).toBe(0);
      });

      it(`${side}: review B N4: three stops at one trigger read their worst order, whatever the book order`, () => {
        // long 3 @ 100 at 95: a sized market stop for 1, a sized stop-limit for 1 with its limit at 90 and a whole
        // stop-limit with its limit at 85. Worst exit first is the worst of every order: the whole one closes all 3 at 85
        const stops = [
          stopOrder(side, at(95), 1, { id: 'market' }),
          stopOrder(side, at(95), 1, { id: 'limit90', extra: { conditionalOrderPrice: at(90) } }),
          stopOrder(side, at(95), 0, { id: 'whole85', extra: { conditionalOrderPrice: at(85) } }),
        ];
        const orders = (order: number[]) => order.map((k) => stops[k]);
        for (const order of [
          [0, 1, 2],
          [0, 2, 1],
          [1, 0, 2],
          [1, 2, 0],
          [2, 0, 1],
          [2, 1, 0],
        ]) {
          const book = enforcedRiskBook({
            market,
            referencePrice: 100,
            positions: [openPosition(side, 3, 100, market)],
            orders: orders(order),
          });
          expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeCloseTo(45 + 0.0005 * 3 * at(85), 6);
        }
      });

      it(`${side}: review A B2: two stops at one trigger fire worst exit first, in any book order`, () => {
        // long 2 @ 100, max loss 25: a stop-limit for the whole position at 95 with its limit at 85, beside a sized
        // market stop for 1 or a whole market stop at 95. Either may fire first; the stop-limit first closes both at 85
        const stopLimit = stopOrder(side, at(95), 0, { id: 'stopLimit', extra: { conditionalOrderPrice: at(85) } });
        const book = (orders: Order[]) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 25 },
            positions: [openPosition(side, 2, 100, market)],
            orders,
          });
        const worst = 30 + 0.0005 * 2 * at(85);
        for (const other of [
          stopOrder(side, at(95), 1, { id: 'sized' }),
          stopOrder(side, at(95), 0, { id: 'whole' }),
        ]) {
          for (const orders of [
            [other, stopLimit],
            [stopLimit, other],
          ]) {
            expect(readEnforcedRiskBudget(book(orders), side)?.committedLoss).toBeCloseTo(worst, 6);
            expect(decide(book(orders), add(0.1))).toMatchObject({ kind: 'refuse' });
          }
        }
      });
    }
  });

  describe('a stop-limit whose limit is on the wrong side of its trigger protects nothing', () => {
    for (const { side, at } of sides) {
      const book = (orders: Order[]) =>
        enforcedRiskBook({ market, referencePrice: 100, positions: [openPosition(side, 1, 100, market)], orders });
      const stopLimit = (trigger: number, limit: number, size = 0) =>
        stopOrder(side, at(trigger), size, { id: 'stop', extra: { conditionalOrderPrice: at(limit) } });

      it(`${side}: as the whole-position stop it leaves the trade unstopped, in the walk and at the gate`, () => {
        // a sell limit at 96 once price falls through 95 rests above the market: it never fills as protection
        const wrong = book([stopLimit(95, 96)]);
        expect(readEnforcedRiskBudget(wrong, side)).toMatchObject({ stopState: 'none', committedLoss: Infinity });
        expect(decide(wrong, side === LONG ? marketBuy(100, 0.1) : marketSell(100, 0.1))).toMatchObject({
          kind: 'refuse',
          reason: 'noStop',
        });
      });

      it(`${side}: as a sized stop ahead of the full stop it is priced as if it were not there`, () => {
        const full = stopOrder(side, at(90), 0, { id: 'full' });
        const wrong = book([stopLimit(95, 96, 1), full]);
        const without = book([full]);
        expect(readEnforcedRiskBudget(wrong, side)?.committedLoss).toBeCloseTo(
          readEnforcedRiskBudget(without, side)?.committedLoss as number,
          9,
        );
        const add = side === LONG ? marketBuy(100, 10) : marketSell(100, 10);
        expect(decide(wrong, add)).toEqual(decide(without, add));
      });

      it(`${side}: a limit on the right side still protects, at its limit where that is worse`, () => {
        // limit 94: exits there; limit at the trigger: exits no better than a market stop there
        expect(readEnforcedRiskBudget(book([stopLimit(95, 94)]), side)?.committedLoss).toBeCloseTo(
          6 + 0.0005 * at(94),
          6,
        );
        const exit = at(95) * (side === LONG ? 1 - 0.0005 : 1 + 0.0005);
        expect(readEnforcedRiskBudget(book([stopLimit(95, 95)]), side)?.committedLoss).toBeCloseTo(
          Math.abs(100 - exit) + 0.0005 * exit,
          6,
        );
      });

      it(`${side}: an edit leaving it on the wrong side cannot be priced, so farther refuses`, () => {
        expect(editStop(book([stopLimit(95, 96)]), side, 'stop', at(94.5), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'stopNotFound',
        });
        // a right-side stop-limit moved farther past its own limit cannot be priced either
        expect(editStop(book([stopLimit(95, 94)]), side, 'stop', at(93), 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'stopNotFound',
        });
      });

      it(`${side}: TEAL-493: moved closer across its limit, it is judged against the trade's loss without it`, () => {
        // long 0.049 @ 60,000, max loss 50: a stop-limit for 0.058 at 58,206 limited at 58,211 protects nothing, a whole
        // stop at 57,194 and a stopless buy for 0.03 at 59,276.5. Moved to 58,574 it exits at 58,211 and the venue's
        // worst falls from 205.84 to 145.00; judged against the max loss alone, it was refused
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const crossed = (trigger: number) => ({
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 50 },
            positions: [openPosition(side, 0.049, 60_000, market)],
            orders: [
              stopOrder(side, at60(trigger), 0.058, {
                id: 'stop',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at60(58_211) },
              }),
              stopOrder(side, at60(57_194), 0, { id: 'far' }),
              limitEntry(side, at60(59_276.5), 0.03, { id: 'entry' }),
            ],
            farthestBrackets: record(side, at60(57_194)),
          }),
          bracketStopOf: () => null,
        });
        const before = readEnforcedRiskBudget(crossed(58_206), side);
        // a wrong-side stop-limit still protects nothing: the trade reads as it does without it
        expect(before?.slices).toEqual([expect.objectContaining({ orderId: 'far' })]);
        expect(before?.committedLoss).toBeGreaterThan(50);
        expect(readEnforcedRiskBudget(crossed(58_574), side)?.committedLoss).toBeLessThan(
          before?.committedLoss as number,
        );
        expect(editStop(crossed(58_206), side, 'stop', at60(58_574), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(crossed(58_206), side, 'stop', at60(58_574), 'snap')).toEqual({ kind: 'allow' });
        // still wrong-side after a closer move, it protects nothing before or after: the edit changes no risk and
        // passes, in both modes, though the trade stays past its max loss
        expect(editStop(crossed(58_206), side, 'stop', at60(58_208), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(crossed(58_206), side, 'stop', at60(58_208), 'snap')).toEqual({ kind: 'allow' });
        // made whole where it stands, or moved closer and made whole, it is still wrong-side and still changes nothing
        for (const toPrice of [58_206, 58_209]) {
          const larger = {
            orderId: 'stop',
            fromPrice: at60(58_206),
            toPrice: at60(toPrice),
            fromNativeSize: 0.058,
            toNativeSize: 'whole' as const,
            reduceOnly: true,
          };
          expect(decideStopEdit(crossed(58_206), side, larger, 'refuse')).toEqual({ kind: 'allow' });
        }
      });

      it(`${side}: TEAL-493: as the only stop, sized, moved across its limit it stops part of an unstopped trade`, () => {
        // long 1 @ 100, max loss 20: a stop-limit for 0.5 at 92 limited at 93 leaves the trade unstopped; at 97 it
        // closes 0.5 at 93 and the rest stays unstopped, as before
        const sized = (trigger: number) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(trigger), 0.5, {
                id: 'stop',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at(93) },
              }),
            ],
          });
        expect(readEnforcedRiskBudget(sized(92), side)).toMatchObject({ stopState: 'none', committedLoss: Infinity });
        expect(readEnforcedRiskBudget(sized(97), side)).toMatchObject({
          stopState: 'partially',
          slices: [expect.objectContaining({ orderId: 'stop', closedSize: 0.5 })],
        });
        expect(editStop(sized(92), side, 'stop', at(97), 'refuse')).toMatchObject({ kind: 'allow' });
      });

      it(`${side}: TEAL-493 review B B1: made smaller across its limit, it still gets no floor from the trade without it`, () => {
        // long 0.019 @ 60,000, max loss 20: a whole stop-limit at 58,263 limited at 58,267, a position-scoped whole stop
        // at 57,370 and stopless buys for 0.01 at 59,271.5 and 0.026 at 58,479.5. Made 0.019 at 59,019 it flattens the
        // trade before the buy at 58,479.5 fills, the far stop goes with the position and that buy has nothing to close
        // it; the smaller branch walks no stranding views, so it keeps the max loss alone as its bound. The refusal
        // names that buy, whose cancel lets the edit through (TEAL-1089)
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 0.019, 60_000, market)],
            orders: [
              stopOrder(side, at60(58_263), 0, {
                id: 'near',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at60(58_267) },
              }),
              stopOrder(side, at60(57_370), 0, { id: 'far', extra: { stopScope: OrderStopScope.Position } }),
              limitEntry(side, at60(59_271.5), 0.01, { id: 'e2' }),
              limitEntry(side, at60(58_479.5), 0.026, { id: 'e1' }),
            ],
            farthestBrackets: record(side, at60(57_370)),
          }),
          bracketStopOf: () => null,
        };
        expect(
          decideStopEdit(
            book,
            side,
            {
              orderId: 'near',
              fromPrice: at60(58_263),
              toPrice: at60(59_019),
              fromNativeSize: 'whole',
              toNativeSize: 0.019,
              reduceOnly: true,
            },
            'refuse',
          ),
        ).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop', unknownBracketEntries: [{ orderId: 'e1' }] });
      });

      it(`${side}: TEAL-493: moved across its limit beside an entry it already left beyond, it stays refused where the listing cannot prove it safe`, () => {
        // The stop-edit property's run 70 (seed 2,100,001): long 0.016 @ 60,000, max loss 20, a whole stop at 59,777
        // limited at 59,794 and a stop for 0.006 at 59,863 limited at 59,864 (both protect nothing), a whole stop at
        // 57,715, a buy for 0.002 at 59,777 stopped at 58,464.75 and a stopless buy for 0.028 at 56,757.5 past every
        // stop. Either stop-limit moved across its limit closes part of the trade sooner, and no world is worse. The
        // strict count reads 41.78 before and after with the stopless buy set aside, past the venue floor's 40.28 before,
        // and the venue's listing cannot prove the edit safe: the stopless buy may fill in part
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 0.016, 60_000, market)],
            orders: [
              stopOrder(side, at60(59_777), 0, { id: 'full', extra: { conditionalOrderPrice: at60(59_794) } }),
              stopOrder(side, at60(57_715), 0, { id: 'far' }),
              stopOrder(side, at60(59_863), 0.006, {
                id: 'wrong',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at60(59_864) },
              }),
              limitEntry(side, at60(59_777), 0.002, { id: 'e2', stopLoss: at60(58_464.75) }),
              limitEntry(side, at60(56_757.5), 0.028, { id: 'e1' }),
            ],
            farthestBrackets: record(side, at60(58_464.75)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e1' ? null : undefined),
        };
        const edits = [
          {
            orderId: 'wrong',
            fromPrice: at60(59_863),
            toPrice: at60(59_874),
            fromNativeSize: 0.006,
            toNativeSize: 0.006,
          },
          {
            orderId: 'full',
            fromPrice: at60(59_777),
            toPrice: at60(59_990),
            fromNativeSize: 'whole' as const,
            toNativeSize: 'whole' as const,
          },
        ];
        for (const edit of edits) {
          const asked = { ...edit, reduceOnly: true };
          expect(decideStopEdit(book, side, asked, 'refuse')).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
          expect(decideStopEdit(book, side, asked, 'snap').kind).not.toBe('allow');
        }
      });

      it(`${side}: TEAL-493: a sized stop-limit moved across its limit may not leave the trade unbounded`, () => {
        // Every size is one lot, so nothing fills in part. Before, once `e2` fills, its whole bracket closes `e` too.
        // After, the two sized stops flatten the trade first, that bracket goes with it, and `e` fills with nothing to
        // close it
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const lot = 0.001;
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 2 },
            positions: [openPosition(side, lot, 60_000, market)],
            orders: [
              stopOrder(side, at60(59_200), lot, { id: 's1', reduceOnly: true }),
              stopOrder(side, at60(59_100), lot, {
                id: 'edited',
                reduceOnly: true,
                extra: { conditionalOrderPrice: at60(59_250) },
              }),
              limitEntry(side, at60(59_500), lot, { id: 'e2', stopLoss: at60(57_000) }),
              limitEntry(side, at60(58_000), lot, { id: 'e' }),
            ],
            farthestBrackets: record(side, at60(57_000)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e' ? null : undefined),
        };
        const edit = {
          orderId: 'edited',
          fromPrice: at60(59_100),
          toPrice: at60(59_400),
          fromNativeSize: lot,
          toNativeSize: lot,
          reduceOnly: true,
        };
        expect(decideStopEdit(book, side, edit, 'refuse')).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
        expect(decideStopEdit(book, side, edit, 'snap').kind).not.toBe('allow');
      });

      it(`${side}: TEAL-493: a stop-limit moved farther is never offered a price past its kept limit`, () => {
        // The stop-edit property's run 1,158 (seed 77,005,001), on master too: long 0.005 @ 60,000, max loss 20, a stop
        // for 0.002 at 59,122, a stop for 0.012 at 58,485.25, a stop-limit for 0.015 at 59,990.25 limited at 57,216.25
        // and a stopless buy for 0.009 at 59,145.5. Moved to 58,485.25 it risks more than the max loss; the max-loss
        // search found 55,947.26, past the limit, where the stop protects nothing (dropping its far limit lowers the
        // loss) and the gate refuses it
        const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 20 },
            positions: [openPosition(side, 0.005, 60_000, market)],
            orders: [
              stopOrder(side, at60(59_122), 0.002, { id: 'full' }),
              stopOrder(side, at60(58_485.25), 0.012, { id: 'sized' }),
              stopOrder(side, at60(59_990.25), 0.015, {
                id: 'sized2',
                extra: { conditionalOrderPrice: at60(57_216.25) },
              }),
              limitEntry(side, at60(59_145.5), 0.009, { id: 'e1' }),
            ],
            farthestBrackets: record(side, at60(59_122)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e1' ? null : undefined),
        };
        const edit = {
          orderId: 'sized2',
          fromPrice: at60(59_990.25),
          toPrice: at60(58_485.25),
          fromNativeSize: 0.015,
          toNativeSize: 0.015,
          reduceOnly: true,
        };
        const pastLimit = (price: number) => (side === LONG ? price < 57_216.25 : price > at60(57_216.25));
        const refused = decideStopEdit(book, side, edit, 'refuse');
        expect(refused).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
        const offered = refused.kind === 'refuse' ? refused.maxLossPrice : null;
        if (offered !== null) {
          expect(pastLimit(offered)).toBe(false);
          expect(decideStopEdit(book, side, { ...edit, toPrice: offered }, 'refuse')).toEqual({ kind: 'allow' });
        }
        const snapped = decideStopEdit(book, side, edit, 'snap');
        if (snapped.kind === 'snap') {
          expect(pastLimit(snapped.price)).toBe(false);
          expect(decideStopEdit(book, side, { ...edit, toPrice: snapped.price }, 'refuse')).toEqual({ kind: 'allow' });
        }
      });
    }
  });

  describe('a stop moved closer never counts an entry the whole-position walk reads beyond as stranded already (round 3b)', () => {
    for (const isLong of [true, false]) {
      const side = isLong ? LONG : SHORT;
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      // the stop-edit property's book, on round prices: a short mirrors the long around 60,000
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const stopless = { orderId: 'stopless', side: entrySide, price: at(59_050), nativeSize: 0.01 };
      const book = (orders: Order[] = []) => ({
        ...enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 0.02, 60_000, market)],
          orders: [
            stopOrder(side, at(59_100), 0, { id: 'full' }),
            stopOrder(side, at(58_300), 0, { id: 'far' }),
            stopOrder(side, at(59_200), 0.02, { id: 'sized' }),
            limitEntry(side, at(59_300), 0.02, { id: 'bracketed', stopLoss: at(58_400) }),
            ...orders,
          ],
          farthestBrackets: record(side, at(58_400)),
        }),
        bracketStopOf: (order: Order) => (order.id === 'stopless' ? null : undefined),
      });
      const withStopless = () => book([limitEntry(side, at(59_050), 0.01, { id: 'stopless' })]);
      const closer = {
        orderId: 'full',
        fromPrice: at(59_100),
        toPrice: at(59_800),
        fromNativeSize: 'whole' as const,
        toNativeSize: 'whole' as const,
        reduceOnly: true,
      };

      it(`${side}: venue stops stand after a flat and brackets go with the position, so moving the full stop closer strands the stopless entry`, () => {
        // At 59,100 the venue stays bounded: the bracketed buy fills first and its stop at 58,400 replaces the whole
        // stops, the sized stop closes part, and the stopless buy fills into a trade that bracket still closes. At
        // 59,800 the full stop closes the trade first; the bracketed buy fills and its stop replaces the whole stops
        // (the far one included), the sized stop closes it, its bracket goes with the flat position, and the stopless
        // buy fills with nothing to close it. The whole-position walk reads that buy as beyond at 59,100, so it was
        // counted as stranded already and the edit passed; every listed world covers it there.
        expect(readEnforcedRiskBudget(withStopless(), side)?.entriesBeyondLastStop).toBe(0);
        // round 5: short of the bracketed buy at 59,300 the stop crosses no entry, so it passes there
        const refusal = {
          kind: 'refuse',
          reason: 'beyondLastStop',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. The resting entry ${entrySide} 0.01 at ${at(59_050)} would fill after the stops close the trade, with no stop loss to close it. Cancel it first. The nearest stop that keeps it covered is ${at(59_299.99)}.`,
          unknownBracketEntries: [stopless],
        };
        expect(decideStopEdit(withStopless(), side, closer, 'refuse')).toEqual(refusal);
        expect(decideStopEdit(withStopless(), side, closer, 'snap')).toEqual({
          kind: 'snap',
          price: at(59_299.99),
        });
        // the advice clears it: with the stopless buy cancelled the edit goes through
        expect(decideStopEdit(book(), side, closer, 'refuse')).toEqual({ kind: 'allow' });
      });
    }
  });

  describe('CodeRabbit review of round 3', () => {
    // zero fees and buffer, as the review's books state them
    const free = { ...market, takerFee: 0 };
    for (const { side, at, entrySide } of sides) {
      const add = (size: number) => (side === LONG ? marketBuy(100, size) : marketSell(100, size));

      it(`${side}: r4869130293: flat with no stop, an unread entry beside a stopped one reads unbounded, not covered`, () => {
        // a buy at 95 stopped at 85 and a buy at 93 whose bracket cannot be read (record 85): with the stopped buy
        // and the candidate cancelled, the unread one may fill with no stop at all
        const book = enforcedRiskBook({
          market: free,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 40 },
          orders: [
            limitEntry(side, at(95), 1, { id: 'stopped', stopLoss: at(85) }),
            limitEntry(side, at(93), 1, { id: 'unread' }),
          ],
          farthestBrackets: record(side, at(85)),
        });
        const unread = { orderId: 'unread', side: entrySide, price: at(93), nativeSize: 1 };
        expect(readEnforcedRiskBudget(book, side)).toMatchObject({ committedLoss: Infinity, entriesBeyondLastStop: 1 });
        const candidate = { ...limitBuy(at(97), 1, { attachedStop: at(85) }), side: entrySide };
        expect(decide(book, candidate)).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
          unknownBracketEntries: [unread],
        });
        // A plan does not establish protection on an existing unread entry (TEAL-540).
        const planned = { ...book, plannedStops: record(side, at(85)) };
        expect(decide(planned, candidate)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: r4869130308: an entry whose stop an amend may have removed is walked as having none`, () => {
        // long 1 @ 100, sized stops for 2 at 97 and 0.5 at 94, a buy for 0.5 at 96 stopped at 85 and a buy for 0.5 at
        // 93 whose stop at 85 an amend may have removed: with the first cancelled, the second fills after both sized
        // stops with nothing to close it
        const orders = [
          stopOrder(side, at(97), 2, { id: 'sized97' }),
          stopOrder(side, at(94), 0.5, { id: 'sized94' }),
          limitEntry(side, at(96), 0.5, { id: 'stopped', stopLoss: at(85) }),
          limitEntry(side, at(93), 0.5, { id: 'removing' }),
        ];
        const book = (removing: boolean) => ({
          ...enforcedRiskBook({
            market: free,
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 50 },
            positions: [openPosition(side, 1, 100, free)],
            orders,
            farthestBrackets: record(side, at(85)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'removing' ? (removing ? null : at(85)) : undefined),
          knownStopsOf: (order: Order) => (order.id === 'removing' ? [at(85)] : []),
        });
        expect(decide(book(true), add(0.1))).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
        });
        // A partial stopped fill can flatten at 94 before the bare walk, so this uses the general beyond-stop refusal.
        // with its stop still in place it carries one of its own
        expect(decide(book(false), add(0.1))).toMatchObject({ kind: 'fits' });
      });

      it(`${side}: r4869130321: the order at each tie is chosen on its own, so a mix of the two is priced`, () => {
        // long 1 @ 100, a whole stop-limit at 96 with its limit at 80, whole stops at 89 and 70, stopless buys for 1
        // at 96 and 90, max loss 50. Moving 89 to 90: entry first at 96 (two lots exit at 80) and stop first at 90 (the
        // buy there fills after the stop and exits at 70) loses 56, where either order everywhere loses 46 or 36
        const book = (near: number, orders: Order[] = [limitEntry(side, at(96), 1, { id: 'a' })]) => ({
          ...enforcedRiskBook({
            market: free,
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 50 },
            positions: [openPosition(side, 1, 100, free)],
            orders: [
              stopOrder(side, at(96), 0, { id: 'stopLimit', extra: { conditionalOrderPrice: at(80) } }),
              stopOrder(side, near, 0, { id: 'near' }),
              stopOrder(side, at(70), 0, { id: 'far' }),
              ...orders,
              limitEntry(side, at(90), 1, { id: 'b' }),
            ],
          }),
          bracketStopOf: () => null,
        });
        expect(readEnforcedRiskBudget(book(at(89)), side)?.committedLoss).toBeCloseTo(37, 9);
        expect(readEnforcedRiskBudget(book(at(90)), side)?.committedLoss).toBeCloseTo(56, 9);
        const edit = { orderId: 'near', fromPrice: at(89), toPrice: at(90) };
        expect(decideStopEdit(book(at(89)), side, edit, 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at(89.99),
          messageInfo: expect.any(Object),
          message: `Stop not moved: that price risks more than the max loss. The resting entry ${entrySide} 1 at ${at(96)} would fill after this stop closes the trade, and only a farther stop closes it. Cancel it first. The nearest stop within the max loss is ${at(89.99)}.`,
          unknownBracketEntries: [{ orderId: 'a', side: entrySide, price: at(96), nativeSize: 1 }],
        });
        expect(decideStopEdit(book(at(89)), side, edit, 'snap')).toEqual({ kind: 'snap', price: at(89.99) });
        expect(decideStopEdit(book(at(89)), side, { ...edit, toPrice: at(89.99) }, 'refuse')).toEqual({
          kind: 'allow',
        });
        expect(decideStopEdit(book(at(89), []), side, edit, 'refuse')).toEqual({ kind: 'allow' });
      });

      it(`${side}: r4869130326: a buy row with nothing left to fill is no entry for a closer stop`, () => {
        // positions still loading: with no entry on the side a closer market stop passes whatever the data
        const book = (orders: Order[]) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            positionsLoaded: false,
            orders: [stopOrder(side, at(90), 0, { id: 'stop' }), ...orders],
          });
        const done = limitEntry(side, at(95), 1, { id: 'done', remaining: 0 });
        expect(editStop(book([]), side, 'stop', at(95), 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book([done]), side, 'stop', at(95), 'refuse')).toEqual({ kind: 'allow' });
        // one with size left still asks for the data
        expect(editStop(book([limitEntry(side, at(95), 1)]), side, 'stop', at(95), 'refuse')).toMatchObject({
          reason: 'unknownSize',
        });
      });
    }
  });

  describe('round 4: reviews A and B', () => {
    const free = { ...market, takerFee: 0 };
    for (const { side, at, entrySide } of sides) {
      const add = (size: number, extra = {}) =>
        side === LONG ? marketBuy(100, size, extra) : marketSell(100, size, extra);
      // review B's books sit around 60,000: a short mirrors the long around it
      const at60 = (x: number) => (side === LONG ? x : 120_000 - x);
      const add60 = (size: number) => (side === LONG ? marketBuy(60_000, size) : marketSell(60_000, size));
      const book60 = (
        maxLoss: number,
        held: number,
        stops: readonly (readonly [id: string, price: number, size: number, limit?: number])[],
        entries: readonly (readonly [id: string, price: number, size: number, stop: number | null])[],
        farthest?: number,
      ) => ({
        ...enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: maxLoss },
          positions: [openPosition(side, held, 60_000, market)],
          orders: [
            ...stops.map(([id, price, size, limit]) =>
              stopOrder(side, at60(price), size, {
                id,
                ...(limit === undefined ? {} : { extra: { conditionalOrderPrice: at60(limit) } }),
              }),
            ),
            ...entries.map(([id, price, size, stop]) =>
              limitEntry(side, at60(price), size, { id, ...(stop === null ? {} : { stopLoss: at60(stop) }) }),
            ),
          ],
          ...(farthest === undefined ? {} : { farthestBrackets: record(side, at60(farthest)) }),
        }),
        bracketStopOf: (order: Order) =>
          entries.some(([id, , , stop]) => id === order.id && stop === null) ? null : undefined,
      });

      it(`${side}: review A B1: flat, a market opening's own stop never covers an unread entry beside it`, () => {
        // flat with no planned stop: a buy at 95 whose bracket cannot be read (record 85) and a market buy for 1 stopped
        // at 85. The opening's stop may close only its own lot, and the buy at 95 may carry none
        const book = enforcedRiskBook({
          market: free,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 40 },
          orders: [limitEntry(side, at(95), 1, { id: 'unread' })],
          farthestBrackets: record(side, at(85)),
        });
        const unread = { orderId: 'unread', side: entrySide, price: at(95), nativeSize: 1 };
        const refused = { kind: 'refuse', reason: 'beyondLastStop', unknownBracketEntries: [unread] };
        expect(decide(book, add(1, { attachedStop: at(85) }))).toMatchObject(refused);
        // the same order resting refuses as well (r4869130293)
        const resting = { ...limitBuy(at(97), 1, { attachedStop: at(85) }), side: entrySide };
        expect(decide(book, resting)).toMatchObject(refused);
        // A plan does not establish protection on an existing unread entry (TEAL-540).
        const planned = { ...book, plannedStops: record(side, at(85)) };
        expect(decide(planned, add(1, { attachedStop: at(85) }))).toMatchObject(refused);
        expect(decide(planned, resting)).toMatchObject(refused);
      });

      describe(`${side}: a stop, an entry and another stop at one trigger may go in that order`, () => {
        // review A B2: long 1 @ 100, a whole stop at 95, a sized stop-limit for 0.9 at 95 with its limit at 94, a whole
        // stop at 70, a buy for 0.1 at 95 stopped at 60 and a stopless buy for 1 at 80. At 95 the whole stop closes the
        // trade, the buy fills and its bracket replaces the stop at 70, the stop-limit closes that 0.1 and the bracket goes
        // with the position: the buy at 80 then fills with no stop
        const book = (sizedAt: number) => ({
          ...enforcedRiskBook({
            market: free,
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 300 },
            positions: [openPosition(side, 1, 100, free)],
            orders: [
              stopOrder(side, at(95), 0, { id: 'near' }),
              stopOrder(side, sizedAt, 0.9, { id: 'sizedLimit', extra: { conditionalOrderPrice: at(94) } }),
              stopOrder(side, at(70), 0, { id: 'far' }),
              limitEntry(side, at(95), 0.1, { id: 'bracketed', stopLoss: at(60) }),
              limitEntry(side, at(80), 1, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(60)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        });
        const bare = { orderId: 'bare', side: entrySide, price: at(80), nativeSize: 1 };

        it('review A B2: the book reads the stopless buy beyond, and an opening refuses', () => {
          expect(readEnforcedRiskBudget(book(at(95)), side)).toMatchObject({
            committedLoss: Infinity,
            entriesBeyondLastStop: 1,
          });
          expect(decide(book(at(95)), add(0.1))).toMatchObject({
            kind: 'refuse',
            reason: 'beyondLastStop',
          });
          // a tick nearer the stop-limit fires first and closes 0.9 of the trade: bounded (every lot priced at 60, the
          // whole-position reading)
          expect(readEnforcedRiskBudget(book(at(96)), side)?.committedLoss).toBeCloseTo(63.5, 9);
        });

        it('review A B2: moving the stop-limit farther onto that trigger refuses in either mode, naming the stopless buy', () => {
          const edit = {
            orderId: 'sizedLimit',
            fromPrice: at(96),
            toPrice: at(95),
            fromNativeSize: 0.9,
            toNativeSize: 0.9,
            reduceOnly: true,
          };
          for (const mode of ['refuse', 'snap'] as const) {
            expect(decideStopEdit(book(at(96)), side, edit, mode)).toMatchObject({
              kind: 'refuse',
              reason: 'beyondLastStop',
              unknownBracketEntries: [bare],
            });
          }
          // with it cancelled, the edit passes
          const cancelled = book(at(96));
          expect(
            decideStopEdit(
              { ...cancelled, orders: cancelled.orders.filter((o) => o.id !== 'bare') },
              side,
              edit,
              'refuse',
            ),
          ).toEqual({ kind: 'allow' });
        });
      });

      it(`${side}: review A B2: a UI snap never lands on the price where a stop, a bracketed buy and a sized stop tie`, () => {
        // review A's seed 22, run 27578: the whole stop moved 59,353 → 59,863 snapped to 59,444.25, the sized stop's
        // and the bracketed buy's own price
        const book = book60(
          100,
          0.034,
          [
            ['full', 59_353, 0],
            ['far', 58_239, 0],
            ['sized', 59_444.25, 0.018],
          ],
          [
            ['e1', 59_444.25, 0.015, 58_170.75],
            ['e2', 59_191.5, 0.018, null],
            ['e3', 58_027.5, 0.02, 55_892.75],
          ],
          55_892.75,
        );
        const edit = {
          orderId: 'full',
          fromPrice: at60(59_353),
          toPrice: at60(59_863),
          fromNativeSize: 'whole' as const,
          toNativeSize: 'whole' as const,
          reduceOnly: true,
        };
        // one tick short of it, the sized stop fires before the bracketed buy can fill
        expect(decideStopEdit(book, side, edit, 'snap')).toEqual({ kind: 'snap', price: at60(59_444.24) });
      });

      it(`${side}: review B B1: a whole and a sized stop at one trigger strand a stopless buy past a bracketed fill there`, () => {
        // long 0.034 @ 60,000: a whole and a sized stop for 0.03 at 59,841, a whole stop at 58,460, a buy for 0.006 at
        // 59,841 stopped at 58,908 and a buy for 0.014 at 59,269.5 known to carry no stop
        const book = book60(
          200,
          0.034,
          [
            ['full', 59_841, 0],
            ['sized', 59_841, 0.03],
            ['far', 58_460, 0],
          ],
          [
            ['e0', 59_841, 0.006, 58_908],
            ['e1', 59_269.5, 0.014, null],
          ],
          58_460,
        );
        expect(readEnforcedRiskBudget(book, side)).toMatchObject({ committedLoss: Infinity, entriesBeyondLastStop: 1 });
        expect(decide(book, add60(0.001))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review B B1: a sized stop spent on the flat trade, a fill, then a far-limit stop-limit at one trigger`, () => {
        // long 1 @ 60,000: a whole stop at 59,800, a sized stop for 1 and a sized stop-limit for 0.5 (its limit at 55,000)
        // at 59,000, a whole stop at 58,000 and a stopless buy for 1 at 59,000. The whole stop closes the trade; at 59,000
        // the sized stop fires on nothing, the buy fills, the stop-limit closes 0.5 at 55,000 and 58,000 the rest
        const book = book60(
          2_500,
          1,
          [
            ['full', 59_800, 0],
            ['sized', 59_000, 1],
            ['stopLimit', 59_000, 0.5, 55_000],
            ['far', 58_000, 0],
          ],
          [['bare', 59_000, 1, null]],
        );
        const exit = (price: number) => at60(price) * (side === LONG ? 1 - 0.0005 : 1 + 0.0005);
        const worst =
          Math.abs(60_000 - exit(59_800)) +
          0.5 * Math.abs(at60(59_000) - at60(55_000)) +
          0.5 * Math.abs(at60(59_000) - exit(58_000)) +
          0.0005 * (exit(59_800) + at60(59_000) + 0.5 * at60(55_000) + 0.5 * exit(58_000));
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeCloseTo(worst, 6);
        expect(decide(book, add60(0.001))).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
      });

      it(`${side}: review B B2: past six tied prices a closer stop edit refuses, as it does at six`, () => {
        // long 0.05 @ 60,000, whole stops at 59,000 and 50,000, a stopless buy for 0.1 at 59,500 and k stopless buys for
        // 0.001, each at a sized stop's trigger for 0.001. Moving 59,000 → 59,900 leaves the buy at 59,500 to the stop
        // at 50,000 (max loss 150)
        const book = (k: number) =>
          book60(
            150,
            0.05,
            [
              ['full', 59_000, 0],
              ['far', 50_000, 0],
              ...Array.from({ length: k }, (_, i) => [`s${i}`, 58_000 + 50 * i, 0.001] as const),
            ],
            [
              ['bare', 59_500, 0.1, null],
              ...Array.from({ length: k }, (_, i) => [`t${i}`, 58_000 + 50 * i, 0.001, null] as const),
            ],
          );
        const edit = {
          orderId: 'full',
          fromPrice: at60(59_000),
          toPrice: at60(59_900),
          fromNativeSize: 'whole' as const,
          toNativeSize: 'whole' as const,
          reduceOnly: true,
        };
        const late = { orderId: 'bare', side: entrySide, price: at60(59_500), nativeSize: 0.1 };
        expect(decideStopEdit(book(6), side, edit, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          maxLossPrice: at60(59_499.99),
          unknownBracketEntries: [late],
        });
        expect(decideStopEdit(book(6), side, edit, 'snap')).toEqual({ kind: 'snap', price: at60(59_499.99) });
        // seven tied prices are not priced, before the edit or after, so nothing past the buy passes; round 5: short of
        // it the stop crosses no entry, so the venue loses no more anywhere and 59,499.99 passes as at six
        expect(readEnforcedRiskBudget(book(7), side)?.committedLoss).toBe(Infinity);
        const refused = decideStopEdit(book(7), side, edit, 'refuse');
        expect(refused).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss', maxLossPrice: at60(59_499.99) });
        expect(followAdvice(book(7), side, edit, refused).sort()).toEqual(['cancelLate', 'nearest']);
        expect(decideStopEdit(book(7), side, edit, 'snap')).toEqual({ kind: 'snap', price: at60(59_499.99) });
      });
    }
  });

  describe('round 5: an admitted stop edit never raises the venue past the larger of the max loss and its loss before', () => {
    type Stop5 = readonly [id: string, price: number, size: number, limit?: number];
    type Entry5 = readonly [id: string, price: number, size: number, stop: number | null];
    interface Book5 {
      readonly center: number;
      readonly maxLoss: number;
      readonly held: number;
      readonly stops: readonly Stop5[];
      readonly entries: readonly Entry5[];
      readonly record: number;
    }
    for (const { side } of sides) {
      const isLong = side === LONG;
      // long-space prices map to the side: a short mirrors the long around the position's entry
      const mirror = (center: number) => (x: number) => (isLong ? x : 2 * center - x);
      const bookOf = ({ center, maxLoss, held, stops, entries, record: farthest }: Book5) => {
        const at = mirror(center);
        return {
          ...enforcedRiskBook({
            market,
            maxLoss: { kind: 'amount', value: maxLoss },
            referencePrice: center,
            positions: [openPosition(side, held, center, market)],
            orders: [
              ...stops.map(([id, price, size, limit]) =>
                stopOrder(side, at(price), size, {
                  id,
                  ...(limit === undefined ? {} : { extra: { conditionalOrderPrice: at(limit) } }),
                }),
              ),
              ...entries.map(([id, price, size, stop]) =>
                limitEntry(side, at(price), size, { id, ...(stop === null ? {} : { stopLoss: at(stop) }) }),
              ),
            ],
            farthestBrackets: record(side, at(farthest)),
          }),
          bracketStopOf: (order: Order) =>
            entries.some(([id, , , stop]) => id === order.id && stop === null) ? null : undefined,
        };
      };
      /** The venue's worst loss over every cancel set, bracket mode and order at a tie, its own stops standing. */
      const venueWorst = ({ center, held, stops, entries }: Book5) => {
        const at = mirror(center);
        const exitAt = (price: number) => price * (isLong ? 1 - 0.0005 : 1 + 0.0005);
        const live = stops.map(([, price, size, limit]) => {
          const exit = exitAt(at(price));
          const worse = limit !== undefined && (isLong ? at(limit) < exit : at(limit) > exit);
          return { price: at(price), size: size === 0 ? ('whole' as const) : size, exit: worse ? at(limit) : exit };
        });
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          const kept = entries
            .filter((_, i) => mask & (1 << i))
            .map(([id, price, size, stop]) => ({
              id,
              price: at(price),
              size,
              ...(stop === null ? {} : { bracket: at(stop) }),
            }));
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
            for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
              const walked = walkVenue({
                isLong,
                fee: 0.0005,
                buffer: 0.0005,
                held: [{ size: held, price: center, id: 'held' }],
                stops: live,
                entries: kept,
                mode,
                dropOnFlat,
              });
              worst = Math.max(worst, walked.loss);
            }
          }
        }
        return worst;
      };
      const moved = (book: Book5, id: string, price: number): Book5 => ({
        ...book,
        stops: book.stops.map((stop): Stop5 => (stop[0] === id ? [id, price, stop[2], stop[3]] : stop)),
      });
      /**
       * Moving `id` to `to` raises the venue past the larger of the max loss and its loss before (the oracle catches it),
       * and the gate admits nothing that does: it refuses in either mode, or snaps to a price that does not.
       */
      const neverRaises = (book: Book5, id: string, to: number, venue: readonly [before: number, after: number]) => {
        const at = mirror(book.center);
        const [, from, size] = book.stops.find((stop) => stop[0] === id) as Stop5;
        const before = venueWorst(book);
        expect(before).toBeCloseTo(venue[0], 2);
        expect(venueWorst(moved(book, id, to))).toBeCloseTo(venue[1], 2);
        expect(venue[1]).toBeGreaterThan(Math.max(book.maxLoss, before));
        const edit = {
          orderId: id,
          fromPrice: at(from),
          toPrice: at(to),
          fromNativeSize: size === 0 ? ('whole' as const) : size,
          toNativeSize: size === 0 ? ('whole' as const) : size,
          reduceOnly: true,
        };
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(bookOf(book), side, edit, mode);
          expect(decision.kind).not.toBe('allow');
          if (decision.kind === 'snap') {
            expect(venueWorst(moved(book, id, at(decision.price)))).toBeLessThanOrEqual(
              Math.max(book.maxLoss, before) + 1e-6,
            );
          }
        }
      };

      it(`${side}: review A B1: a stop-limit moved closer past a buy its bracket closes never strands the buy unpriced`, () => {
        // long 1 @ 100, a stop-limit for 0.99 at 91 (limit 90.9), one for 1 at 91.5 (limit 10) and a buy for 1 at 92
        // stopped at 60. The sized stops never flatten the trade, so the per-order walk reads the buy beyond, but its
        // bracket closes it. At 92 the stop-limit closes the old lot at 10 first, the buy fills, and its bracket replaces
        // every stop: 91.51 → 122.11 (short 91.61 → 122.29)
        neverRaises(
          {
            center: 100,
            maxLoss: 100,
            held: 1,
            stops: [
              ['a', 91, 0.99, 90.9],
              ['b', 91.5, 1, 10],
            ],
            entries: [['e', 92, 1, 60]],
            record: 50,
          },
          'b',
          92,
          isLong ? [91.5056, 122.111] : [91.6134, 122.289],
        );
      });

      it(`${side}: a partly stopped trade whose rest a bracket closes is held to the venue before a stop moves closer`, () => {
        // as above with two stop-limits for 0.5: the trade stays partly stopped before and after, and its stopped part
        // stays within the max loss, but at 92.5 the stop-limit closes half the old lot at 10 before the buy fills
        neverRaises(
          {
            center: 100,
            maxLoss: 60,
            held: 1,
            stops: [
              ['a', 91, 0.5, 90.9],
              ['b', 91.5, 0.5, 10],
            ],
            entries: [['e', 92, 1, 60]],
            record: 50,
          },
          'b',
          92.5,
          isLong ? [81.6812, 97.1385] : [81.8188, 97.3116],
        );
      });

      it(`${side}: a partly stopped trade whose rest a bracket closes is held to the venue before a stop moves farther`, () => {
        // sized stops for 0.5 at 95 and at 50 and a buy for 1 at 92 stopped at 60: moving 95 to 90 lets the buy fill
        // first, and its bracket may then replace both stops
        neverRaises(
          {
            center: 100,
            maxLoss: 50,
            held: 1,
            stops: [
              ['s1', 95, 0.5],
              ['s2', 50, 0.5],
            ],
            entries: [['e', 92, 1, 60]],
            record: 50,
          },
          's1',
          90,
          isLong ? [59.6785, 72.166] : [59.8216, 72.3341],
        );
      });

      it(`${side}: a whole stop moved farther past a farther one is held to the venue, not the whole-position count`, () => {
        // the round-5 venue oracle's first catch on round 4 (seed 2,100,001, run 4, short), in long terms: 0.062 @
        // 60,000, whole stops at 59,864 and 58,347, a sized stop for 0.012 at 59,756.25 and a buy for 0.009 at 56,842.5
        // stopped at 55,972.75. The whole-position walk counts every lot at that bracket, about 250, though it exists
        // only once the trade is flat; moving 59,864 to 56,842.5 leaves 58,347 to close the trade: 20.73 → 97.80 (short
        // 20.85 → 98.07), within that count
        neverRaises(
          {
            center: 60_000,
            maxLoss: 50,
            held: 0.062,
            stops: [
              ['full', 59_864, 0],
              ['far', 58_347, 0],
              ['sized', 59_756.25, 0.012],
            ],
            entries: [['e1', 56_842.5, 0.009, 55_972.75]],
            record: 55_972.75,
          },
          'full',
          56_842.5,
          isLong ? [20.7298, 97.7957] : [20.8497, 98.0699],
        );
      });

      describe("TEAL-491: the venue's listed worlds clear the whole-position over-read", () => {
        it(`${side}: each of two brackets chooses its own scope before a farther stop edit is admitted`, () => {
          const book: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.03,
            stops: [['stop', 59_107, 0]],
            entries: [
              ['e2', 59_420.5, 0.014, 59_271.75],
              ['e1', 59_245.5, 0.025, 58_515.75],
            ],
            record: 58_515.75,
          };
          const at = mirror(60_000);
          const after = moved(book, 'stop', 57_955);
          const truth = (price: number) =>
            Math.max(
              ...([false, 'brackets', 'all'] as const).map(
                (dropOnFlat) =>
                  walkVenue({
                    isLong,
                    fee: 0.0005,
                    buffer: 0.0005,
                    held: [{ size: book.held, price: book.center, id: 'held' }],
                    stops: [{ price: at(price), size: 'whole', exit: at(price) * (isLong ? 0.9995 : 1.0005) }],
                    entries: book.entries.map(([id, price, size, stop]) => ({
                      id,
                      price: at(price),
                      size,
                      bracket: at(stop as number),
                    })),
                    mode: 'wholeStops',
                    mixed: true,
                    partial: 0.001,
                    cancellable: true,
                    dropOnFlat,
                  }).loss,
              ),
            );
          expect(truth(57_955)).toBeLessThan(100);
          // TEAL-525: the budget reads the listed worst, where the strict walk read it over the max loss
          const read = readEnforcedRiskBudget(bookOf(after), side);
          expect(read?.committedLoss).toBeLessThanOrEqual(100);
          expect(read?.committedLoss).toBeGreaterThanOrEqual(truth(57_955) - 3e-5);
          const edit = { orderId: 'stop', fromPrice: at(59_107), toPrice: at(57_955), reduceOnly: true };
          expect(decideStopEdit(bookOf(book), side, edit, 'refuse')).toEqual({ kind: 'allow' });
          expect(truth(55_000)).toBeGreaterThan(100);
          expect(decideStopEdit(bookOf(book), side, { ...edit, toPrice: at(55_000) }, 'refuse').kind).toBe('refuse');
        });

        it(`${side}: a stop moved farther past a bracketed buy passes where the venue stays within the max loss`, () => {
          // The simple-book property's farther over-refusals (5 and 12 per 40,000 runs before TEAL-491): long 0.06 @
          // 60,000 stopped at 59,869, a buy for 0.023 at 59,190.5 stopped at 58,931.75, max loss 100. Moving the stop
          // to 58,542 takes the venue from 19.44 to 98.98 (short 19.52 to 99.22), within the max loss. The whole-
          // position walk prices the buy's lot at the far stop's exit beside the old one, though its own bracket
          // closes that size first, and refused it naming 58,637.69; every venue world now lists within the max loss.
          const book: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.06,
            stops: [['stop', 59_869, 0]],
            entries: [['e1', 59_190.5, 0.023, 58_931.75]],
            record: 58_931.75,
          };
          const at = mirror(60_000);
          expect(venueWorst(book)).toBeCloseTo(isLong ? 19.4383 : 19.5242, 3);
          expect(venueWorst(moved(book, 'stop', 58_542))).toBeCloseTo(isLong ? 98.9787 : 99.2239, 3);
          const edit = {
            orderId: 'stop',
            fromPrice: at(59_869),
            toPrice: at(58_542),
            fromNativeSize: 'whole' as const,
            toNativeSize: 'whole' as const,
            reduceOnly: true,
          };
          // TEAL-525: the budget reads the venue's listed worst, not the strict walk's over-read past the max loss
          expect(readEnforcedRiskBudget(bookOf(moved(book, 'stop', 58_542)), side)?.committedLoss).toBeCloseTo(
            isLong ? 98.9787 : 99.2239,
            3,
          );
          expect(decideStopEdit(bookOf(book), side, edit, 'refuse')).toEqual({ kind: 'allow' });
          expect(decideStopEdit(bookOf(book), side, edit, 'snap')).toEqual({ kind: 'allow' });
          // past the venue's own max-loss price it still refuses
          const past = { ...edit, toPrice: at(58_480) };
          expect(venueWorst(moved(book, 'stop', 58_480))).toBeGreaterThan(100);
          expect(decideStopEdit(bookOf(book), side, past, 'refuse')).toMatchObject({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          });
        });
      });

      describe('TEAL-525: decisions agree with the budget reading of the asked book', () => {
        it(`${side}: a farther edit every listed world after holds within the max loss passes, though the book before is not listed`, () => {
          // PR #4291 review B, stop-edit seed 13,000,001 run 13,449 (short): 0.045 @ 60,000 stopped at 60,717 with sells
          // for 0.021 at 60,117.5 stopped at 61,213.25 and 0.022 at 60,776.5 stopped at 61,258.25, max loss 100. The
          // book before cannot be listed, so the edit to 61,308 was refused naming 61,282.46 while the budget read the
          // asked book at about 99.16
          const book: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.045,
            stops: [['stop', 59_283, 0]],
            entries: [
              ['e1', 59_882.5, 0.021, 58_786.75],
              ['e2', 59_223.5, 0.022, 58_741.75],
            ],
            record: 58_741.75,
          };
          const at = mirror(60_000);
          const asked = readEnforcedRiskBudget(bookOf(moved(book, 'stop', 58_692)), side)?.committedLoss ?? Infinity;
          expect(asked).toBeLessThanOrEqual(100);
          expect(asked).toBeGreaterThanOrEqual(venueWorst(moved(book, 'stop', 58_692)) - 3e-5);
          const edit = { orderId: 'stop', fromPrice: at(59_283), toPrice: at(58_692), reduceOnly: true };
          expect(decideStopEdit(bookOf(book), side, edit, 'refuse')).toEqual({ kind: 'allow' });
        });

        it(`${side}: an entry's stop moved farther is refused as over only where the budget reads the book before over`, () => {
          // PR #4291 review A, round 2: the TEAL-491 book above with its stop at 58,542 reads 98.98 (short 99.22) of 100,
          // but moving the buy's stop from 58,931.75 to 58,900 was refused as already over the max loss
          const base: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.06,
            stops: [['stop', 58_542, 0]],
            entries: [['e1', 59_190.5, 0.023, 58_931.75]],
            record: 58_931.75,
          };
          const at = mirror(60_000);
          const before = bookOf(base);
          expect(readEnforcedRiskBudget(before, side)?.committedLoss).toBeLessThanOrEqual(100);
          const after = bookOf({ ...base, entries: [['e1', 59_190.5, 0.023, 58_900]] });
          const amend = { orderId: 'e1', fromStop: at(58_931.75), toStop: at(58_900) };
          expect(decideEntryStopAmend(before, after, side, amend)).toMatchObject({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          });
        });

        it(`${side}: an opening amend reads the trade as the budget does`, () => {
          // PR #4291 merge reviews A and B: master's TEAL-476 amend read "already over" from the strict walk, so on
          // the book above (98.98 of 100, short 99.22) enlarging the buy from 0.023 to 0.024 said it already risks
          // more. The budget reads the amended book at 99.33, within the max loss, so the amend passes as asked
          const base: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.06,
            stops: [['stop', 58_542, 0]],
            entries: [['e1', 59_190.5, 0.023, 58_931.75]],
            record: 58_931.75,
          };
          const at = mirror(60_000);
          const book = bookOf(base);
          expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeLessThanOrEqual(100);
          const larger = { orderId: 'e1', toPrice: at(59_190.5), toNativeSize: 0.024 };
          expect(decideOpeningAmend(book, larger, 'refuse')).toEqual({ kind: 'allow' });
          const enlarged = bookOf({ ...base, entries: [['e1', 59_190.5, 0.024, 58_931.75]] });
          expect(readEnforcedRiskBudget(enlarged, side)?.committedLoss).toBeLessThanOrEqual(100);
          // past what the venue holds within the max loss it still refuses, and never as already over
          const far = { ...larger, toNativeSize: 0.05 };
          expect(decideOpeningAmend(book, far, 'refuse')).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
        });

        it(`${side}: an opening amend's headroom is the venue's loss before, where the listing reads it`, () => {
          // PR #4291 final review B, round 4: the strict walk read this trade unbounded and the listing 62.15 past a
          // max loss of 50, and this pinned that a finite listing beside an unbounded strict reading bounds nothing
          // (the amend refused). Master's TEAL-512 walk now reads it bounded (62.23), so the listed 62.15 is the
          // headroom: moving the buy to 0.001 at 58,750 leaves the venue at 59.42, no worse than before, and passes
          const base: Book5 = {
            center: 60_000,
            maxLoss: 50,
            held: 0.032,
            stops: [['stop', 58_220.25, 0.033]],
            entries: [['e1', 58_702.5, 0.006, 58_234.75]],
            record: 58_234.75,
          };
          const at = mirror(60_000);
          const before = readEnforcedRiskBudget(bookOf(base), side)?.committedLoss ?? Infinity;
          const after = bookOf({ ...base, entries: [['e1', 58_750, 0.001, 58_234.75]] });
          expect(readEnforcedRiskBudget(after, side)?.committedLoss).toBeLessThanOrEqual(before);
          const amend = { orderId: 'e1', toPrice: at(58_750), toNativeSize: 0.001 };
          for (const mode of ['snap', 'refuse'] as const) {
            expect(decideOpeningAmend(bookOf(base), amend, mode)).toEqual({ kind: 'allow' });
          }
        });

        it(`${side}: an opening amend priced better is judged strict, its gap fill at the old terms unlisted`, () => {
          // PR #4291 final review B, accepted over-refusal (fail closed): the budget reads 10.00 of 50 (long), and
          // moving the buy from 59,562.5 to 59,158 leaves the venue at 9.60, but inside the cancel-and-replace gap a
          // lot may fill at the old price, which the listing does not model; the strict walk reads it at 73.37
          const base: Book5 = {
            center: 60_000,
            maxLoss: 50,
            held: 0.044,
            stops: [['stop', 59_860.75, 0]],
            entries: [['e1', 59_562.5, 0.001, 58_410]],
            record: 58_410,
          };
          const at = mirror(60_000);
          const book = bookOf(base);
          expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeLessThanOrEqual(50);
          const better = { orderId: 'e1', toPrice: at(59_158), toNativeSize: 0.001 };
          expect(decideOpeningAmend(book, better, 'refuse')).toMatchObject({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          });
        });

        it(`${side}: an opening amend's listed reading spends only headroom the listing read`, () => {
          // PR #4291 review A, round 5: where the book before cannot be listed its budget is the strict over-read, and
          // an amend the listing reads exactly must not spend it. Book A: the venue goes 67.08 → 118.83 past 94 (strict
          // 146.39 → 150.05, listed after 118.83); book B, a buy tied with the whole stop: 57.95 → 62.86 past 58
          const bookA: Book5 = {
            center: 60_000,
            maxLoss: 94,
            held: 0.01,
            stops: [
              ['sized', 57_749, 0.001],
              ['whole', 57_393.25, 0],
            ],
            entries: [
              ['e0', 59_152.5, 0.028, 58_589.25],
              ['e1', 57_995.5, 0.006, 56_870.25],
              ['e2', 58_358.5, 0.026, 58_072.25],
            ],
            record: 56_870.25,
          };
          const bookB: Book5 = {
            center: 60_000,
            maxLoss: 58,
            held: 0.036,
            stops: [
              ['sized', 57_935.25, 0.001],
              ['whole', 58_480.25, 0],
            ],
            entries: [['e0', 58_480.25, 0.007, 58_468.25]],
            record: 58_468.25,
          };
          const at = mirror(60_000);
          for (const mode of ['snap', 'refuse'] as const) {
            const a = { orderId: 'e1', toPrice: at(58_606), toNativeSize: 0.006 };
            expect(decideOpeningAmend(bookOf(bookA), a, mode).kind).not.toBe('allow');
            const b = { orderId: 'e0', toPrice: at(59_783.75), toNativeSize: 0.004 };
            expect(decideOpeningAmend(bookOf(bookB), b, mode).kind).not.toBe('allow');
          }
        });

        it(`${side}: property: an admitted opening amend keeps the venue within the larger of the max loss and its loss before`, { timeout: process.env.R525_AMEND_RUNS ? 1_800_000 : 300_000, meta: { testBudget: { runsEnv: 'R525_AMEND_RUNS', reason: 'Opening-amend venue-world sweep beyond the routine 300 books.' } } }, () => {
          // PR #4291 review A, round 5: opening amends had no property against the venue. Simple books: a position, a
          // whole stop and maybe a sized one, one to three bracketed buys; one amend each (larger, a worse or better
          // price, or both). What either mode admits, as asked or capped, keeps the venue at the new terms within the
          // larger of the max loss and its loss before. A necessary check: the gate also prices a gap fill at the old
          // terms.
          const RUNS = Number(process.env.R525_AMEND_RUNS ?? 300);
          const SEED = Number(process.env.R525_AMEND_SEED ?? 5_250_001);
          const at = mirror(60_000);
          const exitAt = (price: number) => price * (isLong ? 1 - 0.0005 : 1 + 0.0005);
          const venue = ({ center, held, stops, entries }: Book5) => {
            const live = stops.map(([, price, size]) => ({
              price: at(price),
              size: size === 0 ? ('whole' as const) : size,
              exit: exitAt(at(price)),
            }));
            let worst = 0;
            for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
              for (const dropOnFlat of [false, 'all'] as const) {
                const walked = walkVenue({
                  isLong,
                  fee: 0.0005,
                  buffer: 0.0005,
                  held: [{ size: held, price: center, id: 'held' }],
                  stops: live,
                  entries: entries.map(([id, price, size, stop]) => ({
                    id,
                    price: at(price),
                    size,
                    ...(stop === null ? {} : { bracket: at(stop) }),
                  })),
                  mode,
                  mixed: true,
                  partial: 0.001,
                  cancellable: true,
                  dropOnFlat,
                });
                worst = Math.max(worst, walked.loss);
              }
            }
            return worst;
          };
          const stats = { admitted: 0, capped: 0, refused: 0 };
          for (let run = 0; run < RUNS; run++) {
            const random = seededRandom(run + SEED + (isLong ? 0 : 7_919));
            const pick = (n: number) => Math.floor(random() * n);
            const lots = (n: number) => (1 + pick(n)) / 1_000;
            const price = (from: number, span: number) => from - pick(span * 4) / 4;
            const held = lots(50);
            const whole = price(59_700, 2_500);
            const stops: Stop5[] = [['whole', whole, 0]];
            if (random() < 0.5) stops.push(['sized', price(59_800, 2_000), lots(Math.round(held * 1_000))]);
            const entries: Entry5[] = [];
            for (let i = 1 + pick(3); i > 0; i--) {
              const entry = price(59_800, 2_000);
              entries.push([`e${i}`, entry, lots(30), entry - 100 - pick(1_400 * 4) / 4]);
            }
            const record = Math.min(...entries.map(([, , , stop]) => stop as number), whole);
            const base: Book5 = { center: 60_000, maxLoss: 30 + pick(120), held, stops, entries, record };
            const [id, from, size, bracket] = entries[pick(entries.length)];
            const roll = random();
            const toSize = roll < 0.25 ? size : size + lots(10);
            const worse = Math.min(59_990, from + 100 + pick(1_400 * 4) / 4);
            const toPrice = roll < 0.5 ? worse : roll < 0.75 ? from - 100 - pick(800) : from;
            const amended = (nativeSize: number, to: number): Book5 => ({
              ...base,
              entries: entries.map((e): Entry5 => (e[0] === id ? [id, to, nativeSize, bracket] : e)),
            });
            const before = venue(base);
            const tolerance = 1e-5 * (1 + entries.length);
            for (const mode of ['snap', 'refuse'] as const) {
              const amend = { orderId: id, toPrice: at(toPrice), toNativeSize: toSize };
              const decision = decideOpeningAmend(bookOf(base), amend, mode);
              if (decision.kind === 'refuse') {
                stats.refused++;
                continue;
              }
              const terms =
                decision.kind === 'cap'
                  ? amended(decision.nativeSize, isLong ? decision.price : 120_000 - decision.price)
                  : amended(toSize, toPrice);
              stats[decision.kind === 'cap' ? 'capped' : 'admitted']++;
              const after = venue(terms);
              if (after > Math.max(base.maxLoss, before) + tolerance) {
                throw new Error(
                  `run ${run} (${mode}): ${JSON.stringify(decision)} takes the venue ${before} → ${after}` +
                    ` past ${base.maxLoss}: ${JSON.stringify({ base, id, toSize, toPrice })}`,
                );
              }
            }
          }
          expect(stats.admitted + stats.capped).toBeGreaterThan(RUNS / 5);
          expect(stats.refused).toBeGreaterThan(RUNS / 5);
        });

        it(`${side}: an edit of a stop past the market reads the book as the budget does`, () => {
          // PR #4291 round 7, reviews A and B: the listing declines an override of a stop past the market, though it
          // lists that stop in place, so these edits read the strict over-read the budget does not
          const at = mirror(60_000);
          const unbounded = (decision: unknown) => JSON.stringify(decision).includes('unboundedTrade');
          // A: the budget reads 26.58, bounded; refusing the sized stop's move warned the trade still unbounded
          const bookA: Book5 = {
            center: 60_000,
            maxLoss: 20,
            held: 0.02,
            stops: [
              ['whole', 59_076, 0],
              ['sized', 60_015.25, 0.05],
            ],
            entries: [
              ['e0', 59_586.5, 0.02, null],
              ['e1', 59_572.5, 0.005, 58_656.75],
            ],
            record: 58_656.75,
          };
          expect(readEnforcedRiskBudget(bookOf(bookA), side)).not.toHaveProperty('warning');
          const moveA = { orderId: 'sized', fromPrice: at(60_015.25), toPrice: at(59_648.25), reduceOnly: true };
          const refusedA = decideStopEdit(bookOf(bookA), side, moveA, 'refuse');
          expect(refusedA.kind).toBe('refuse');
          expect(unbounded(refusedA)).toBe(false);
          // B: admitted, still past the market; the budget after reads 37.23 of 100, bounded
          const bookB: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.01,
            stops: [
              ['whole', 58_804, 0],
              ['sized', 60_019.25, 0.01],
            ],
            entries: [
              ['e0', 59_551.5, 0.01, null],
              ['e1', 59_287.5, 0.02, null],
              ['e2', 59_617.5, 0.02, 58_864.75],
            ],
            record: 58_864.75,
          };
          const moveB = { orderId: 'sized', fromPrice: at(60_019.25), toPrice: at(60_145.25), reduceOnly: true };
          const admittedB = decideStopEdit(bookOf(bookB), side, moveB, 'refuse');
          expect(admittedB.kind).toBe('allow');
          expect(unbounded(admittedB)).toBe(false);
          expect(readEnforcedRiskBudget(bookOf(moved(bookB, 'sized', 60_145.25)), side)).not.toHaveProperty('warning');
          // C: the budget reads 48.99 of 50 (the venue's worst); a farther edit is not refused as already over
          const bookC: Book5 = {
            center: 60_000,
            maxLoss: 50,
            held: 0.045,
            stops: [['full', 60_071, 0]],
            entries: [
              ['e0', 59_398.5, 0.008, 57_833.75],
              ['e1', 57_157.5, 0.019, 55_500.75],
            ],
            record: 55_000,
          };
          expect(readEnforcedRiskBudget(bookOf(bookC), side)?.committedLoss).toBeLessThanOrEqual(50);
          const moveC = { orderId: 'full', fromPrice: at(60_071), toPrice: at(59_800), reduceOnly: true };
          for (const mode of ['refuse', 'snap'] as const) {
            expect(decideStopEdit(bookOf(bookC), side, moveC, mode)).not.toMatchObject({ reason: 'overRisked' });
          }
        });

        it(`${side}: a stop-limit moved past its own limit is offered the limit itself where that passes`, () => {
          // PR #4291 review A: long 0.03 @ 60,000, a stop at 59,000 limited at 58,990, a whole stop at 57,000 and a buy for
          // 0.01 at 59,500.5 stopped at 58,000.75, max loss 100; moving the stop to 58,900 named a tick short of the limit
          const book: Book5 = {
            center: 60_000,
            maxLoss: 100,
            held: 0.03,
            stops: [
              ['stop', 59_000, 0, 58_990],
              ['far', 57_000, 0],
            ],
            entries: [['e1', 59_500.5, 0.01, 58_000.75]],
            record: 58_000.75,
          };
          const at = mirror(60_000);
          const edit = { orderId: 'stop', fromPrice: at(59_000), toPrice: at(58_900), reduceOnly: true };
          expect(decideStopEdit(bookOf(book), side, { ...edit, toPrice: at(58_990) }, 'refuse')).toEqual({ kind: 'allow' });
          expect(decideStopEdit(bookOf(book), side, edit, 'refuse')).toMatchObject({ maxLossPrice: at(58_990) });
          expect(decideStopEdit(bookOf(book), side, edit, 'snap')).toEqual({ kind: 'snap', price: at(58_990) });
        });
      });

      describe('TEAL-551: partial-fill tie coverage', () => {
        // Stop-edit seed 2,100,001, run 9,560; mirrored to pin both directions.
        const book: Book5 = {
          center: 60_000,
          maxLoss: 100,
          held: 0.035,
          stops: [
            ['full', 59_181.49, 0.038],
            ['sized', 59_028, 0.034],
            ['sized2', 58_844.25, 0.035, 57_705.25],
          ],
          entries: [
            ['e3', 59_028, 0.016, null],
            ['e2', 59_181.5, 0.028, null],
            ['e1', 59_028, 0.017, 58_424.75],
          ],
          record: 58_424.75,
        };
        const at = mirror(book.center);
        const venueLoss = (partial?: number, fullPrice = book.stops[0][1], entries = book.entries) =>
          walkVenue({
            isLong,
            fee: 0.0005,
            buffer: 0.0005,
            held: [{ size: book.held, price: book.center, id: 'held' }],
            stops: book.stops.map(([id, originalPrice, size, limit]) => {
              const price = id === 'full' ? fullPrice : originalPrice;
              return {
                price: at(price),
                size,
                exit: limit === undefined ? at(price) * (isLong ? 0.9995 : 1.0005) : at(limit),
              };
            }),
            entries: entries.map(([id, price, size, stop]) => ({
              id,
              price: at(price),
              size,
              ...(stop === null ? {} : { bracket: at(stop) }),
            })),
            mode: 'wholeStops',
            mixed: true,
            partial,
            dropOnFlat: 'all',
            lossOnly: true,
          }).loss;

        it(`${side}: partial fills expose the unbounded world missing from complete-fill controls`, () => {
          expect(venueLoss()).toBeLessThan(Infinity);
          expect(venueLoss(0.001)).toBe(Infinity);
        });

        it(`${side}: TEAL-551: the budget must include the unbounded partial-fill tie`, () => {
          expect(readEnforcedRiskBudget(bookOf(book), side)?.committedLoss).toBe(venueLoss(0.001));
        });

        it(`${side}: offers only the cancel, as no stop added to e3 passes the gate`, () => {
          // Infinity to 169.87 (short 170.15) is still over the max loss of 100: the add keeps the max-loss rule, and a
          // far stop would raise every venue world (review B of #4281: 82.61 to 563.06 at 50,000)
          for (const stop of [58_424.75, 58_900, 59_000, 59_027.99]) {
            const entries = book.entries.map(([id, price, size, own]): Entry5 => [
              id,
              price,
              size,
              id === 'e3' ? stop : own,
            ]);
            expect(
              decideEntryStopAmend(bookOf(book), bookOf({ ...book, entries }), side, {
                orderId: 'e3',
                toStop: at(stop),
              }),
            ).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
          }
          expect(readEnforcedRiskBudget(bookOf(book), side)?.warning).toEqual(
            unboundedWarning([
              { orderId: 'e3', side: isLong ? OrderSide.Buy : OrderSide.Sell, price: at(59_028), nativeSize: 0.016 },
            ]),
          );
        });

        it(`${side}: preserves a closer snap and names its remaining unbounded exposure`, () => {
          const warning = {
            message: expect.stringContaining('The trade is still unbounded.'),
            messageInfo: { kind: 'unboundedTrade' },
            entries: expect.arrayContaining([
              {
                orderId: 'e3',
                side: isLong ? OrderSide.Buy : OrderSide.Sell,
                price: at(59_028),
                nativeSize: 0.016,
              },
            ]),
          };
          const budget = readEnforcedRiskBudget(bookOf(book), side);
          expect(budget).toMatchObject({
            committedLoss: Infinity,
            remaining: -Infinity,
            warning,
          });
          expect(budget?.warning?.message).toContain('To protect the trade, cancel it.');
          const edit = {
            orderId: 'full',
            fromPrice: at(59_028),
            toPrice: at(59_254),
            fromNativeSize: 0.038,
            toNativeSize: 0.038,
            reduceOnly: true,
          };
          expect(decideStopEdit(bookOf(book), side, edit, 'snap')).toMatchObject({
            kind: 'snap',
            price: at(59_181.49),
            warning,
          });
          const reduce = isLong ? marketSell : marketBuy;
          expect(decideEnforcedRisk(bookOf(book), reduce(60_000, 0.001, { reduceOnly: true }))).toEqual({
            kind: 'allow',
            why: 'reducing',
          });
        });

        it(`${side}: refuses risk-adding sends and stop edits while the book is unbounded`, () => {
          const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
          const entry = (id: string, price: number, nativeSize: number) => ({
            orderId: id,
            side: entrySide,
            price: at(price),
            nativeSize,
          });
          const add = isLong ? marketBuy : marketSell;
          const limit = {
            side: entrySide,
            legs: [{ price: at(59_100), nativeSize: 0.001, marketFilled: false }],
            attachedStop: at(58_000),
          };
          // a checked cancel is the refusal's one instruction: the trade's warning names e3, which would not send it
          for (const [candidate, cancel] of [
            [add(60_000, 0.001), [entry('e1', 59_028, 0.017)]],
            [limit, [entry('e3', 59_028, 0.016), entry('e1', 59_028, 0.017)]],
          ] as const) {
            const cancelText = `Cancel the resting ${cancel.length === 1 ? 'entry' : 'entries'} ${
              cancel.length === 1
                ? `${entrySide} 0.017 at ${at(59_028)}`
                : `${entrySide} 0.016 at ${at(59_028)} and ${entrySide} 0.017 at ${at(59_028)}`
            }, then retry this order.`;
            expect(enforceOpeningRisk(bookOf(book), candidate, 'cap')).toEqual({
              send: false,
              decision: {
                kind: 'refuse',
                reason: 'beyondLastStop',
                reducingSize: 0,
                openingSize: 0.001,
                unknownBracketEntries: cancel,
              },
              message: `Not sent. ${cancelText}`,
              messageInfo: {
                kind: 'openingRefused',
                params: {
                  closing: 'none',
                  why: { kind: 'checkedAdvice', params: { reason: 'beyondLastStop', entries: cancel } },
                },
              },
            });
          }
          // with every cancel already in flight no cancel is checked, and the warning waits on it, never asking again
          const pending = bookOf(book);
          const cancelling = {
            ...pending,
            orders: pending.orders.map((order) =>
              order.id.startsWith('e') ? { ...order, status: OrderStatus.Canceling } : order,
            ),
          };
          const warned = [{ ...entry('e3', 59_028, 0.016), cancelling: true }];
          const warning = {
            message: `The trade is still unbounded. The entry ${entrySide} 0.016 at ${at(59_028)} is being cancelled and may fill before the cancel lands; wait for it.`,
            messageInfo: { kind: 'unboundedTrade', params: { entries: warned } },
            entries: warned,
          };
          for (const candidate of [add(60_000, 0.001), limit]) {
            expect(enforceOpeningRisk(cancelling, candidate, 'cap')).toEqual({
              send: false,
              decision: {
                kind: 'refuse',
                reason: 'beyondLastStop',
                reducingSize: 0,
                openingSize: 0.001,
                warning,
              },
              message: `Not sent. This order or a resting entry would fill past the last stop loss, with no stop to close it. ${warning.message}`,
              messageInfo: {
                kind: 'openingRefused',
                params: {
                  closing: 'none',
                  why: {
                    kind: 'unboundedTrade',
                    params: {
                      entries: warned,
                      preceding: { kind: 'riskReason', params: { reason: 'beyondLastStop' } },
                    },
                  },
                },
              },
            });
          }
          const edit = {
            orderId: 'full',
            fromPrice: at(59_181.49),
            fromNativeSize: 0.038,
            reduceOnly: true,
          };
          for (const proposal of [
            { ...edit, toPrice: at(59_000), toNativeSize: 0.038 },
            { ...edit, toPrice: edit.fromPrice, toNativeSize: 0.037 },
          ]) {
            for (const mode of ['refuse', 'snap'] as const) {
              const decision = decideStopEdit(bookOf(book), side, proposal, mode);
              expect(decision).toMatchObject({ kind: 'refuse' });
              if (decision.kind !== 'refuse') throw new Error('unbounded book admitted a risk-adding edit');
              expect(decision.message).toContain('still unbounded');
              expect(decision.message).toContain(`0.016 at ${at(59_028)}`);
              expect(decision.messageInfo?.kind).toBe('stopEditUnbounded');
            }
          }
        });

        it(`${side}: preserves every close-by-stop entry alongside the unbounded warning`, () => {
          const decision = decideStopEdit(
            bookOf(book),
            side,
            {
              orderId: 'full',
              fromPrice: at(59_181.49),
              toPrice: at(60_001),
              fromNativeSize: 0.038,
              toNativeSize: 0.038,
              reduceOnly: true,
            },
            'refuse',
          );
          expect(decision.kind).toBe('allow');
          expect(decision.warning?.message).toContain('Past the market this stop fires at once.');
          expect(decision.warning?.message).toContain('still unbounded');
          expect(new Set(decision.warning?.entries.map((entry) => entry.orderId))).toEqual(new Set(['e1', 'e2', 'e3']));
          expect(decision.warning?.messageInfo).toMatchObject({
            kind: 'unboundedTrade',
            params: { preceding: { kind: 'stopCloseWarning' } },
          });
        });

        it(`${side}: a crossing edit from a bounded book refuses or keeps the partial-fill venue bounded`, () => {
          const from = 59_027;
          expect(venueLoss(0.001, from)).toBeLessThan(Infinity);
          const edit = {
            orderId: 'full',
            fromPrice: at(from),
            toPrice: at(59_254),
            fromNativeSize: 0.038,
            toNativeSize: 0.038,
            reduceOnly: true,
          };
          const maxLoss = 200;
          expect(venueLoss(0.001, from)).toBeLessThan(maxLoss);
          const decision = decideStopEdit(bookOf({ ...book, maxLoss }), side, edit, 'snap');
          if (decision.kind !== 'refuse') {
            const price = decision.kind === 'snap' ? decision.price : edit.toPrice;
            expect(venueLoss(0.001, at(price))).toBeLessThanOrEqual(maxLoss);
          }
        });
      });

      it(`${side}: TEAL-491: listing the venue's worlds at its bounds decides within a drag frame`, { timeout: DRAG_FRAME_TEST_TIMEOUT_MS }, () => {
        // four cancellable entries (one bracketed, each filling wholly or in part, off every stop's price) and three sized
        // stops, two tied, are the most a decision lists; a stop edit (both of its listings) and the budget's billion-lot
        // probe (an opening's cap search) each stay within 500 ms
        const at = mirror(100);
        const book = {
          ...enforcedRiskBook({
            market,
            maxLoss: { kind: 'amount', value: 10 },
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders: [
              stopOrder(side, at(95), 0, { id: 'full' }),
              stopOrder(side, at(94), 0.3, { id: 's1' }),
              stopOrder(side, at(93), 0.3, { id: 's2', extra: { conditionalOrderPrice: at(90) } }),
              stopOrder(side, at(93), 0.4, { id: 's3' }),
              limitEntry(side, at(94.5), 0.2, { id: 'e1', stopLoss: at(85) }),
              limitEntry(side, at(93.5), 0.2, { id: 'e2' }),
              limitEntry(side, at(92.5), 0.1, { id: 'e3' }),
              limitEntry(side, at(91), 0.2, { id: 'e4' }),
            ],
            farthestBrackets: record(side, at(84)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e1' ? undefined : null),
        };
        const edits = [
          { orderId: 'full', fromPrice: at(95), toPrice: at(96), reduceOnly: true },
          { orderId: 'full', fromPrice: at(95), toPrice: at(90), reduceOnly: true },
          { orderId: 's1', fromPrice: at(94), toPrice: at(97), reduceOnly: true },
        ];
        for (const edit of edits)
          for (const mode of ['snap', 'refuse'] as const) {
            withinDragFrame(book, (counted) => decideStopEdit(counted, side, edit, mode));
          }
        withinDragFrame(book, (counted) => readEnforcedRiskBudget(counted, side, { price: 100, marketFilled: true }));
      });

      it(`${side}: a refused stop edit closer beside ten entries and tied stop-limits decides within a drag frame`, { timeout: DRAG_FRAME_TEST_TIMEOUT_MS }, () => {
        // review A (round 5): two tied prices, each with four sized stop-limits and a bracketed buy, and eight mixed
        // buys, the last a tick inside the far stop so every price closer crosses it, took a second or more per decision
        // in snap mode; the bound is generous so a slow CI host still passes
        const at = mirror(100);
        const orders: Order[] = [stopOrder(side, at(95), 0, { id: 'full' }), stopOrder(side, at(80), 0, { id: 'far' })];
        for (const [k, price] of [94, 93].entries()) {
          for (let i = 0; i < 4; i++) {
            orders.push(
              stopOrder(side, at(price), 0.05, {
                id: `t${k}${i}`,
                extra: { conditionalOrderPrice: at(price - 1 - i) },
              }),
            );
          }
          orders.push(limitEntry(side, at(price), 0.1, { id: `te${k}`, stopLoss: at(85) }));
        }
        for (let i = 0; i < 8; i++) {
          orders.push(
            limitEntry(side, at(i === 7 ? 80.01 : 92 - i * 0.5), 0.05, {
              id: `m${i}`,
              ...(i % 3 === 0 ? { stopLoss: at(82 - i) } : {}),
            }),
          );
        }
        const book = {
          ...enforcedRiskBook({
            market,
            maxLoss: { kind: 'amount', value: 10 },
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders,
            farthestBrackets: record(side, at(70)),
          }),
          bracketStopOf: (order: Order) =>
            order.id === 'm1' || order.id === 'm4' || order.id === 'm7' ? null : undefined,
        };
        const edit = { orderId: 'far', fromPrice: at(80), toPrice: at(96), reduceOnly: true };
        for (const mode of ['snap', 'refuse'] as const) {
          withinDragFrame(book, (counted) => decideStopEdit(counted, side, edit, mode));
          const decision = decideStopEdit(book, side, edit, mode);
          expect(decision).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
        }
      });
    }
  });

  describe('round 6: a side with no position walks the sized flatten from its start, and the venue floor is a lower bound', () => {
    for (const { side, at, entrySide } of sides) {
      const isLong = side === LONG;
      const exitAt = (price: number) => price * (isLong ? 1 - 0.0005 : 1 + 0.0005);
      type Stop6 = { readonly price: number; readonly size: number | 'whole'; readonly limit?: number };
      /** The venue's worst loss over every cancel set, bracket mode, bracket drop on flat and order at a tie. */
      const venueWorst = ({
        held = [],
        closed = 0,
        brackets = [],
        stops,
        entries,
      }: {
        held?: readonly VenueLot[];
        closed?: number;
        brackets?: readonly { price: number; size: number }[];
        stops: readonly Stop6[];
        entries: readonly VenueEntry[];
      }) => {
        const live = stops.map(({ price, size, limit }) => {
          const exit = exitAt(price);
          return { price, size, exit: limit !== undefined && (isLong ? limit < exit : limit > exit) ? limit : exit };
        });
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
            for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
              const walked = walkVenue({
                isLong,
                fee: 0.0005,
                buffer: 0.0005,
                held,
                closed,
                brackets,
                stops: live,
                entries: entries.filter((_, i) => mask & (1 << i)),
                mode,
                dropOnFlat,
              });
              worst = Math.max(worst, walked.loss);
            }
          }
        }
        return worst;
      };

      it(`${side}: review A B1: flat beside resting stops, a market opening's own stop takes part in the sized flatten`, () => {
        // No position; a whole stop at 85.5, a stop-limit for 1 at 96 limited at 91, a stopless buy for 1 at 88, and a
        // market buy for 0.01 stopped at 73.5. Its stop may replace the whole stop, the stop-limit then closes the 0.01, and
        // the trade is flat with no stop left for the buy at 88. Rounds 3 to 5 admitted it at 14.88 (short 14.95)
        const fill = isLong ? 100 * 1.0005 : 100 * 0.9995;
        expect(
          venueWorst({
            held: [{ size: 0.01, price: fill, id: 'opening' }],
            closed: 0.0005 * 0.01 * fill,
            brackets: [{ price: at(73.5), size: 0.01 }],
            stops: [
              { price: at(85.5), size: 'whole' },
              { price: at(96), size: 1, limit: at(91) },
            ],
            entries: [{ id: 'bare', price: at(88), size: 1 }],
          }),
        ).toBe(Infinity);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 20 },
            orders: [
              stopOrder(side, at(85.5), 0, { id: 'whole' }),
              stopOrder(side, at(96), 1, { id: 'limited', extra: { conditionalOrderPrice: at(91) } }),
              limitEntry(side, at(88), 1, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(73.5)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        const opening = { ...(isLong ? marketBuy(100, 0.01) : marketSell(100, 0.01)), attachedStop: at(73.5) };
        expect(decide(book, opening)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review A B1: flat beside resting stops, a sized stop made whole and moved closer meets the sized flatten`, () => {
        // No position; sized stops for 2 at 86 and at 60.5, a stopless buy for 0.5 at 80 and a buy for 0.1 at 90.5 stopped
        // at 68. Making the 60.5 stop whole at 70.22: the buy at 90.5 fills, its bracket replaces that whole stop, the stop
        // at 86 closes the 0.1 and the bracket goes with it, and the buy at 80 fills with no stop. Rounds 3 to 5 allowed it
        const entries = [
          { id: 'bare', price: at(80), size: 0.5 },
          { id: 'bracketed', price: at(90.5), size: 0.1, bracket: at(68) },
        ];
        const near = { price: at(86), size: 2 };
        const before = venueWorst({ stops: [near, { price: at(60.5), size: 2 }], entries });
        expect(before).toBeCloseTo(isLong ? 10.26 : 10.32, 2);
        expect(venueWorst({ stops: [near, { price: at(70.22), size: 'whole' }], entries })).toBe(Infinity);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 2 },
            orders: [
              stopOrder(side, at(86), 2, { id: 'near' }),
              stopOrder(side, at(60.5), 2, { id: 'far' }),
              limitEntry(side, at(80), 0.5, { id: 'bare' }),
              limitEntry(side, at(90.5), 0.1, { id: 'bracketed', stopLoss: at(68) }),
            ],
            farthestBrackets: record(side, at(68)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        const edit = {
          orderId: 'far',
          fromPrice: at(60.5),
          toPrice: at(70.22),
          fromNativeSize: 2,
          toNativeSize: 'whole' as const,
          reduceOnly: true,
        };
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(book, side, edit, mode);
          expect(decision.kind).not.toBe('allow');
          if (decision.kind === 'snap') {
            expect(
              venueWorst({ stops: [near, { price: decision.price, size: 'whole' }], entries }),
            ).toBeLessThanOrEqual(Math.max(2, before) + 1e-6);
          }
        }
      });

      /**
       * Long 0.1 @ 100, a whole stop at 96, a sized stop for 1 at 94.5 and a reserved buy for 1 with no stop that fills
       * at 95 in one world and at 97 in the other. Moving the whole stop to 94.8 takes the venue from 1.55 to 2.87 (short
       * 1.57 → 2.89), past both the max loss of 1 and its loss before.
       */
      const reservedBook = (reserved: EnforcedRiskWorkingEntry) =>
        enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 1 },
          positions: [openPosition(side, 0.1, 100, market)],
          orders: [stopOrder(side, at(96), 0, { id: 'whole' }), stopOrder(side, at(94.5), 1, { id: 'sized' })],
          extraEntries: [reserved],
          farthestBrackets: record(side, at(94.5)),
        });
      /** The venue with the whole stop at `whole`: the buy rests and fills at 95, or it fills at 97 (at once or first). */
      const reservedVenue = (whole: number) => {
        const stops = [
          { price: whole, size: 'whole' as const },
          { price: at(94.5), size: 1 },
        ];
        const held = { size: 0.1, price: 100, id: 'held' };
        return Math.max(
          venueWorst({ held: [held], stops, entries: [{ id: 'reserved', price: at(95), size: 1 }] }),
          venueWorst({
            held: [held, { size: 1, price: at(97), id: 'reserved' }],
            closed: 0.0005 * at(97),
            stops,
            entries: [],
          }),
        );
      };
      const neverRaisesPastFloor = (book: EnforcedRiskBook) => {
        const before = reservedVenue(at(96));
        expect(before).toBeCloseTo(isLong ? 1.5541 : 1.5659, 3);
        expect(reservedVenue(at(94.8))).toBeCloseTo(isLong ? 2.8728 : 2.8872, 3);
        expect(readEnforcedRiskVenueFloor(book, side)).toBeLessThanOrEqual(before + 1e-9);
        const edit = { orderId: 'whole', fromPrice: at(96), toPrice: at(94.8), reduceOnly: true };
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(book, side, edit, mode);
          expect(decision.kind).not.toBe('allow');
          if (decision.kind === 'snap') {
            expect(reservedVenue(decision.price)).toBeLessThanOrEqual(Math.max(1, before) + 1e-6);
          }
        }
      };

      it(`${side}: review A B2: a reservation that may have filled unheard at a worse price raises no floor past the venue`, () => {
        // its lots may have filled unheard at 97 (`worstFill`): round 5's floor walked it at 95 paying 97 (3.05), in no
        // venue world
        neverRaisesPastFloor(
          reservedBook({
            side: entrySide,
            price: at(95),
            nativeSize: 1,
            marketFilled: false,
            stop: null,
            worstFill: { price: at(97), marketFilled: false },
          }),
        );
      });

      it(`${side}: a stop edit beside forty resting entries and a full tie group decides within a drag frame`, { timeout: DRAG_FRAME_TEST_TIMEOUT_MS }, () => {
        // review B (round 5): one price holding a bracketed buy and seven stop-limits, beside forty buys, half of them
        // stopless, took 0.4 s per decision on a loaded host; the bound is generous so a slow CI host still passes
        const orders: Order[] = [stopOrder(side, at(95), 0, { id: 'full' }), stopOrder(side, at(80), 0, { id: 'far' })];
        for (let i = 0; i < 7; i++) {
          orders.push(stopOrder(side, at(94), 0.05, { id: `t${i}`, extra: { conditionalOrderPrice: at(93 - i) } }));
        }
        orders.push(limitEntry(side, at(94), 0.1, { id: 'tie', stopLoss: at(85) }));
        for (let i = 0; i < 40; i++) {
          orders.push(
            limitEntry(side, at(i === 39 ? 80.01 : 93.5 - i * 0.3), 0.02, {
              id: `m${i}`,
              ...(i % 2 === 0 ? { stopLoss: at(81 - (i % 5)) } : {}),
            }),
          );
        }
        const book = {
          ...enforcedRiskBook({
            market,
            maxLoss: { kind: 'amount', value: 10 },
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, market)],
            orders,
            farthestBrackets: record(side, at(70)),
          }),
          bracketStopOf: (order: Order) =>
            order.id.startsWith('m') && Number(order.id.slice(1)) % 2 === 1 ? null : undefined,
        };
        for (const edit of [
          { orderId: 'far', fromPrice: at(80), toPrice: at(96), reduceOnly: true },
          { orderId: 'full', fromPrice: at(95), toPrice: at(90), reduceOnly: true },
          { orderId: 'far', fromPrice: at(80), toPrice: at(75), reduceOnly: true },
        ]) {
          for (const mode of ['snap', 'refuse'] as const) {
            withinDragFrame(book, (counted) => decideStopEdit(counted, side, edit, mode));
          }
        }
      });

      it(`${side}: an entry that may have filled unheard may hold its bracket from the start, so sized stops flatten it there`, () => {
        // The round-6 floor property's find (seed 6,100,001, run 1,980, short), in long terms: no position, a whole
        // stop-limit at 95 (limit 92), a whole stop at 86, and reserved sells that may have filled unheard: a stopless one
        // for 0.5 at 95 (worst 97.5), one for 0.5 at 94.5 stopped at 79.75 (worst 96) and a stopless one for 1 at 94.5
        // (worst 97). If the bracketed one filled unheard, its bracket replaces the whole stops, the stop made sized 0.5
        // at 95 closes it, and the stopless entry at 95 fills after it with no stop
        expect(
          venueWorst({
            held: [{ size: 0.5, price: at(96), id: 'unheard' }],
            closed: 0.0005 * 0.5 * at(96),
            brackets: [{ price: at(79.75), size: 0.5 }],
            stops: [
              { price: at(95), size: 0.5, limit: at(92) },
              { price: at(86), size: 'whole' },
            ],
            entries: [
              { id: 'e3', price: at(95), size: 0.5 },
              { id: 'e1', price: at(94.5), size: 1 },
            ],
          }),
        ).toBe(Infinity);
        const reserved = (price: number, nativeSize: number, worst: number, stop: number | null) => ({
          side: entrySide,
          price: at(price),
          nativeSize,
          marketFilled: false,
          stop: stop === null ? null : at(stop),
          worstFill: { price: at(worst), marketFilled: false },
        });
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 50 },
          orders: [
            stopOrder(side, at(95), 0, { id: 'near', extra: { conditionalOrderPrice: at(92) } }),
            stopOrder(side, at(86), 0, { id: 'far' }),
          ],
          extraEntries: [reserved(95, 0.5, 97.5, null), reserved(94.5, 0.5, 96, 79.75), reserved(94.5, 1, 97, null)],
          farthestBrackets: record(side, at(79.75)),
        });
        const edit = {
          orderId: 'near',
          fromPrice: at(95),
          toPrice: at(95),
          fromNativeSize: 'whole' as const,
          toNativeSize: 0.5,
          reduceOnly: true,
        };
        for (const mode of ['refuse', 'snap'] as const)
          expect(decideStopEdit(book, side, edit, mode).kind).not.toBe('allow');
      });

      it(`${side}: review B: a reserved rider that may never fill leaves the sized stops to flatten what is surely held`, () => {
        // Long 0.015 @ 60,000 (review B's short, mirrored), whole stops at 59,600 and 59,400, a sized stop for 0.025 at
        // 59,600, stopless buys for 0.013 and 0.010 at 59,600, a buy for 0.005 at 59,898.5 stopped at 59,000, and a market
        // rider for 0.013 in flight with no stop of its own. Where the rider never fills, the bracket replaces the whole
        // stops, the sized stop closes the trade at 59,600 first, and the stopless buys fill with no stop. Master and rounds
        // 1 to 5 counted 51.33 with the rider in, as though it had surely filled
        const px = (x: number) => (isLong ? x : 120_000 - x);
        expect(
          venueWorst({
            held: [{ size: 0.015, price: 60_000, id: 'held' }],
            stops: [
              { price: px(59_600), size: 'whole' },
              { price: px(59_400), size: 'whole' },
              { price: px(59_600), size: 0.025 },
            ],
            entries: [
              { id: 'bare1', price: px(59_600), size: 0.013 },
              { id: 'bare2', price: px(59_600), size: 0.01 },
              { id: 'bracketed', price: px(59_898.5), size: 0.005, bracket: px(59_000) },
            ],
          }),
        ).toBe(Infinity);
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 60_000,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.015, 60_000, market)],
            orders: [
              stopOrder(side, px(59_600), 0, { id: 'whole' }),
              stopOrder(side, px(59_400), 0, { id: 'far' }),
              stopOrder(side, px(59_600), 0.025, { id: 'sized' }),
              limitEntry(side, px(59_600), 0.013, { id: 'bare1' }),
              limitEntry(side, px(59_600), 0.01, { id: 'bare2' }),
              limitEntry(side, px(59_898.5), 0.005, { id: 'bracketed', stopLoss: px(59_000) }),
            ],
            extraEntries: [{ side: entrySide, price: 60_000, nativeSize: 0.013, marketFilled: true, stop: null }],
            farthestBrackets: record(side, px(59_000)),
          }),
          bracketStopOf: (order: Order) => (order.id.startsWith('bare') ? null : undefined),
        };
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        const opening = isLong ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001);
        expect(decide(book, opening)).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      });

      it(`${side}: review A B2: a reservation that may still rest at older terms raises no floor past the venue`, () => {
        // amended to 97 from older terms at 95 that may still rest (`latestRest`): round 5's floor walked it at 95 paying 97
        neverRaisesPastFloor(
          reservedBook({
            side: entrySide,
            price: at(97),
            nativeSize: 1,
            marketFilled: false,
            stop: null,
            latestRest: at(95),
          }),
        );
      });
    }
  });

  describe('TEAL-504: an entry counts at the worst of every set of terms it may stand at', () => {
    for (const { side, at, entrySide } of sides) {
      const isLong = side === LONG;
      const exitAt = (price: number) => price * (isLong ? 1 - 0.0005 : 1 + 0.0005);
      const opened = isLong ? 100 * 1.0005 : 100 * 0.9995;
      type Stop504 = { readonly price: number; readonly size: number | 'whole'; readonly limit?: number };
      /** A reservation the gate reads as one entry: its own terms and bracket, older terms, or an unheard fill. */
      type Reserved504 = {
        readonly id: string;
        readonly price: number;
        readonly size: number;
        readonly bracket?: number;
        readonly worst?: number;
        readonly rest?: number;
        readonly restBracket?: number;
      };
      /**
       * The venue's worst loss: each reservation cancelled, resting at its own or its older terms, held from the start
       * at its worst fill, or half at one of those and half at another; with every set of plain entries the trader may
       * cancel, every bracket mode, brackets staying or going once flat, and every order at a tie (`walkVenue`).
       */
      const venueTruth = ({
        held = [],
        stops,
        reserved,
        entries = [],
        opening,
      }: {
        held?: readonly VenueLot[];
        stops: readonly Stop504[];
        reserved: readonly Reserved504[];
        entries?: readonly VenueEntry[];
        opening?: { readonly size: number; readonly bracket?: number };
      }) => {
        const live = stops.map(({ price, size, limit }) => {
          const exit = exitAt(price);
          return { price, size, exit: limit !== undefined && (isLong ? limit < exit : limit > exit) ? limit : exit };
        });
        type Part = { entries: VenueEntry[]; lots: VenueLot[]; brackets: { price: number; size: number }[] };
        const join = (a: Part, b: Part): Part => ({
          entries: [...a.entries, ...b.entries],
          lots: [...a.lots, ...b.lots],
          brackets: [...a.brackets, ...b.brackets],
        });
        const options = reserved.map((r): Part[] => {
          const resting = (price: number, bracket: number | undefined) => (size: number) => ({
            entries: [{ id: r.id, price, size, ...(bracket === undefined ? {} : { bracket }) }],
            lots: [],
            brackets: [],
          });
          const places: ((size: number) => Part)[] = [
            resting(r.price, r.bracket),
            ...(r.rest === undefined ? [] : [resting(r.rest, r.restBracket ?? r.bracket)]),
            ...(r.worst === undefined
              ? []
              : [
                  (size: number) => ({
                    entries: [],
                    lots: [{ id: r.id, price: r.worst as number, size }],
                    brackets: r.bracket === undefined ? [] : [{ price: r.bracket, size }],
                  }),
                ]),
          ];
          return [
            { entries: [], lots: [], brackets: [] },
            ...places.map((place) => place(r.size)),
            ...places.flatMap((a, i) => places.slice(i + 1).map((b) => join(a(r.size / 2), b(r.size / 2)))),
          ];
        });
        let combos: Part[][] = [[]];
        for (const option of options) combos = combos.flatMap((chosen) => option.map((part) => [...chosen, part]));
        const openingLots = opening ? [{ id: 'opening', price: opened, size: opening.size }] : [];
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          for (const chosen of combos) {
            const lots = [...chosen.flatMap((part) => part.lots), ...openingLots];
            for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
              for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
                const walked = walkVenue({
                  isLong,
                  fee: 0.0005,
                  buffer: 0.0005,
                  held: [...held, ...lots],
                  closed: lots.reduce((total, lot) => total + 0.0005 * lot.size * lot.price, 0),
                  stops: live,
                  brackets: [
                    ...chosen.flatMap((part) => part.brackets),
                    ...(opening?.bracket === undefined ? [] : [{ price: opening.bracket, size: opening.size }]),
                  ],
                  entries: [...entries.filter((_, i) => mask & (1 << i)), ...chosen.flatMap((part) => part.entries)],
                  mode,
                  dropOnFlat,
                });
                worst = Math.max(worst, walked.loss);
              }
            }
          }
        }
        return worst;
      };
      const stopOrders = (stops: readonly (Stop504 & { readonly id: string })[]) =>
        stops.map((s) =>
          stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
            id: s.id,
            ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
          }),
        );
      const marketOpening = (size: number) => (isLong ? marketBuy(100, size) : marketSell(100, size));
      /** An opening the gate admits leaves the venue within the max loss; one it refuses names the reason. */
      const admitsWithin = (
        book: EnforcedRiskBook,
        size: number,
        maxLoss: number,
        venue: (admitted: number) => number,
      ) => {
        const decision = decide(book, marketOpening(size));
        if (decision.kind === 'refuse') return decision;
        expect(decision.kind === 'fits' || decision.kind === 'cap').toBe(true);
        const admitted = decision.kind === 'cap' ? decision.availableSize : size;
        expect(venue(admitted)).toBeLessThanOrEqual(maxLoss + 1e-6);
        return decision;
      };

      describe(`${side}: review A F1: lots that may have filled unheard are held from the start`, () => {
        // Long 0.01 @ 100, a stop-limit for 0.5 at 99 limited at 50, a whole stop at 80, and a reserved stopless buy for 1
        // at 85 that may have filled unheard at 100.5. Held from the start, the stop-limit closes 0.5 of it at 50 and the
        // whole stop the rest; walked at 85 only, the gate counted 21.13 against a venue of 35.80 (short 21.17, 35.85)
        const stops = (sized: number, whole: number) => [
          { id: 'limited', price: at(99), size: sized, limit: at(50) },
          { id: 'whole', price: whole, size: 'whole' as const },
        ];
        const book = (sized: number, maxLoss: number) =>
          enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: maxLoss },
            positions: [openPosition(side, 0.01, 100, market)],
            orders: stopOrders(stops(sized, at(80))),
            extraEntries: [
              {
                side: entrySide,
                price: at(85),
                nativeSize: 1,
                marketFilled: false,
                stop: null,
                worstFill: { price: at(100.5), marketFilled: false },
              },
            ],
            farthestBrackets: record(side, at(80)),
          });
        const venue = (sized: number, whole = at(80), opening?: number) =>
          venueTruth({
            held: [{ id: 'held', price: 100, size: 0.01 }],
            stops: stops(sized, whole),
            reserved: [{ id: 'reserved', price: at(85), size: 1, worst: at(100.5) }],
            ...(opening === undefined ? {} : { opening: { size: opening } }),
          });

        it('the count covers the venue', () => {
          expect(venue(0.5)).toBeCloseTo(isLong ? 35.8 : 35.85, 2);
          expect(readEnforcedRiskBudget(book(0.5, 40), side)?.committedLoss).toBeGreaterThanOrEqual(venue(0.5) - 1e-6);
          // with the stop-limit for 1: 8.62 counted against 38.27
          expect(readEnforcedRiskBudget(book(1, 40), side)?.committedLoss).toBeGreaterThanOrEqual(venue(1) - 1e-6);
        });

        it('max loss 40: moving the whole stop 80 → 70 is no longer admitted (venue 35.80 → 40.90)', () => {
          const before = venue(0.5);
          expect(venue(0.5, at(70))).toBeCloseTo(isLong ? 40.9 : 40.95, 1);
          const edit = { orderId: 'whole', fromPrice: at(80), toPrice: at(70), reduceOnly: true };
          for (const mode of ['refuse', 'snap'] as const) {
            const decision = decideStopEdit(book(0.5, 40), side, edit, mode);
            expect(decision.kind).not.toBe('allow');
            if (decision.kind === 'snap') {
              expect(venue(0.5, decision.price)).toBeLessThanOrEqual(Math.max(40, before) + 1e-6);
            }
          }
        });

        it('max loss 30: a market opening of 0.1 is refused (it fitted at 26.14 while the venue is at 37.82)', () => {
          expect(admitsWithin(book(0.5, 30), 0.1, 30, (size) => venue(0.5, at(80), size)).kind).toBe('refuse');
          // the stop-limit for 1: a 0.05 opening with max loss 20 fitted at 11.13 (venue 39.28)
          expect(admitsWithin(book(1, 20), 0.05, 20, (size) => venue(1, at(80), size)).kind).toBe('refuse');
        });
      });

      it(`${side}: review A F2: an amend that landed fills at its own terms, where its bracket may flatten the trade`, () => {
        // Long 0.1 @ 100, a whole stop at 90.5, a sized stop for 0.1 at 70, a stopless buy for 0.1 at 80, and a reserved
        // buy amended from 75 (bracket 70) to 94.5 (bracket 80), unanswered. Where the amend landed, the buy at 94.5
        // fills, its bracket replaces the stops, fires first at 80 and leaves the buy there unstopped. The gate placed it
        // at 75 only and fitted a 0.1 opening at 9.50 (short 9.52; re-verdict A's rebuild, with or without a record), and
        // with the amend landed it refused
        const reserved: EnforcedRiskWorkingEntry = {
          side: entrySide,
          price: at(94.5),
          nativeSize: 0.1,
          marketFilled: false,
          stop: at(70),
          knownStops: [at(70), at(80)],
          latestRest: at(75),
        };
        const book = (entry: EnforcedRiskWorkingEntry, farthestBrackets: EnforcedRiskBook['farthestBrackets']) => ({
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.1, 100, market)],
            orders: [
              stopOrder(side, at(90.5), 0, { id: 'whole' }),
              stopOrder(side, at(70), 0.1, { id: 'sized' }),
              limitEntry(side, at(80), 0.1, { id: 'bare' }),
            ],
            extraEntries: [entry],
            farthestBrackets,
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        });
        expect(
          venueTruth({
            held: [{ id: 'held', price: 100, size: 0.1 }],
            stops: [
              { price: at(90.5), size: 'whole' },
              { price: at(70), size: 0.1 },
            ],
            entries: [{ id: 'bare', price: at(80), size: 0.1 }],
            reserved: [
              { id: 'reserved', price: at(94.5), size: 0.1, bracket: at(80), rest: at(75), restBracket: at(70) },
            ],
            opening: { size: 0.1 },
          }),
        ).toBe(Infinity);
        const { latestRest: _pending, ...landed } = reserved;
        for (const entry of [reserved, landed]) {
          for (const farthest of [record(side, at(70)), {}]) {
            expect(decide(book(entry, farthest), marketOpening(0.1))).toMatchObject({
              kind: 'refuse',
              reason: 'beyondLastStop',
            });
          }
        }
      });

      it(`${side}: review B B1: a closer stop-limit edit beside an unheard fill raises the venue no more`, () => {
        // No position, max loss 5.9: a whole stop-limit at 88 limited at 80, a whole stop at 85, sized stops for 0.5 at 92,
        // at 86 (limited at 83) and at 85, and a reserved stopless buy for 0.5 at 91.5 that may have filled unheard at 92.
        // Moving the stop-limit to 93.5 lets it close that held lot at 80 before the sized stop at 92 can: the venue goes
        // 5.79 → 6.04 (short 5.81 → 6.06), and the gate allowed it
        const stops = (moved: number) => [
          { id: 'full2', price: moved, size: 'whole' as const, limit: at(80) },
          { id: 'full1', price: at(85), size: 'whole' as const },
          { id: 's92', price: at(92), size: 0.5 },
          { id: 's86', price: at(86), size: 0.5, limit: at(83) },
          { id: 's85', price: at(85), size: 0.5 },
        ];
        const reserved = { id: 'reserved', price: at(91.5), size: 0.5, worst: at(92) };
        const venue = (moved: number) => venueTruth({ stops: stops(moved), reserved: [reserved] });
        const before = venue(at(88));
        expect(before).toBeCloseTo(isLong ? 5.79 : 5.807, 2);
        expect(venue(at(93.5))).toBeCloseTo(isLong ? 6.043 : 6.057, 2);
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 5.9 },
          orders: stopOrders(stops(at(88))),
          extraEntries: [
            {
              side: entrySide,
              price: at(91.5),
              nativeSize: 0.5,
              marketFilled: false,
              stop: null,
              worstFill: { price: at(92), marketFilled: false },
            },
          ],
          farthestBrackets: record(side, at(60)),
        });
        expect(readEnforcedRiskVenueFloor(book, side)).toBeLessThanOrEqual(before + 1e-9);
        const edit = { orderId: 'full2', fromPrice: at(88), toPrice: at(93.5), reduceOnly: true };
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(book, side, edit, mode);
          expect(decision.kind).not.toBe('allow');
          if (decision.kind === 'snap') expect(venue(decision.price)).toBeLessThanOrEqual(Math.max(5.9, before) + 1e-6);
        }
      });

      it(`${side}: review B B2: older terms that fill before a sized stop-limit price the opening at that limit`, () => {
        // No position, max loss 20: a whole stop at 88, a sized stop for 2 at 90 limited at 84, and a reserved stopless
        // buy for 1 at 90 whose older terms rest at 88.5. At its own terms it fills at 90 before the sized stop there,
        // which closes it and a 1 opening at 84: 22.27 past 20. The gate walked it at 88.5 only and fitted the opening
        const stops = [
          { id: 'whole', price: at(88), size: 'whole' as const },
          { id: 'sized', price: at(90), size: 2, limit: at(84) },
        ];
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 20 },
          orders: stopOrders(stops),
          extraEntries: [
            { side: entrySide, price: at(90), nativeSize: 1, marketFilled: false, stop: null, latestRest: at(88.5) },
          ],
          farthestBrackets: record(side, at(60)),
        });
        const venue = (opening: number) =>
          venueTruth({
            stops,
            reserved: [{ id: 'reserved', price: at(90), size: 1, rest: at(88.5) }],
            opening: { size: opening },
          });
        expect(venue(1)).toBeCloseTo(isLong ? 22.27 : 22.29, 1);
        admitsWithin(book, 1, 20, venue);
      });

      it(`${side}: review B B2: an unheard fill held from the start prices a capped opening at the stop-limit's limit`, () => {
        // No position, max loss 1: a whole stop-limit at 89 limited at 83, sized stops for 1 at 84.5 and for 2 at 85, and
        // a reserved stopless buy for 0.1 at 85 that may have filled unheard at 88.5. Held, it and the opening both close
        // at 83: a 0.2 opening capped to 0.034 reached 1.141
        const stops = [
          { id: 'whole', price: at(89), size: 'whole' as const, limit: at(83) },
          { id: 'sized1', price: at(84.5), size: 1 },
          { id: 'sized2', price: at(85), size: 2 },
        ];
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 1 },
          orders: stopOrders(stops),
          extraEntries: [
            {
              side: entrySide,
              price: at(85),
              nativeSize: 0.1,
              marketFilled: false,
              stop: null,
              worstFill: { price: at(88.5), marketFilled: false },
            },
          ],
          farthestBrackets: record(side, at(60)),
        });
        const venue = (opening: number) =>
          venueTruth({
            stops,
            reserved: [{ id: 'reserved', price: at(85), size: 0.1, worst: at(88.5) }],
            opening: { size: opening },
          });
        expect(venue(0.034)).toBeCloseTo(isLong ? 1.141 : 1.141, 1);
        admitsWithin(book, 0.2, 1, venue);
      });

      it(`${side}: a stop edit beside reservations at several terms and a full tie group decides within a drag frame`, { timeout: DRAG_FRAME_TEST_TIMEOUT_MS }, () => {
        // the round-6 perf book (a full tie group beside forty buys) with three reservations that each stand at more than
        // one set of terms: every world the count walks is a whole walk with its ties, so the bound is the same 500 ms
        const orders: Order[] = [stopOrder(side, at(95), 0, { id: 'full' }), stopOrder(side, at(80), 0, { id: 'far' })];
        for (let i = 0; i < 7; i++) {
          orders.push(stopOrder(side, at(94), 0.05, { id: `t${i}`, extra: { conditionalOrderPrice: at(93 - i) } }));
        }
        orders.push(limitEntry(side, at(94), 0.1, { id: 'tie', stopLoss: at(85) }));
        orders.push(stopOrder(side, at(92.25), 0.2, { id: 'sized', extra: { conditionalOrderPrice: at(70) } }));
        for (let i = 0; i < 40; i++) {
          orders.push(
            limitEntry(side, at(i === 39 ? 80.01 : 93.5 - i * 0.3), 0.02, {
              id: `m${i}`,
              ...(i % 2 === 0 ? { stopLoss: at(81 - (i % 5)) } : {}),
            }),
          );
        }
        const reservedTerms = [
          { id: 'r1', shape: 'unheard', price: at(92.5), size: 0.3, worst: at(99.5) },
          { id: 'r2', shape: 'older', price: at(91.5), size: 0.2, rest: at(93.75), worst: at(93.75), bracket: at(84) },
          {
            id: 'r3',
            shape: 'pending',
            price: at(90.5),
            size: 0.2,
            rest: at(88),
            bracket: at(82),
            restBracket: at(78),
          },
        ] as const;
        for (const entries of [40, 8]) {
          const book = {
            ...enforcedRiskBook({
              market,
              maxLoss: { kind: 'amount', value: 10 },
              referencePrice: 100,
              positions: [openPosition(side, 1, 100, market)],
              orders: orders.filter((order) => !order.id.startsWith('m') || Number(order.id.slice(1)) < entries),
              extraEntries: reservedTerms.flatMap((r) => reservedEntries(r, entrySide, isLong)),
              farthestBrackets: record(side, at(70)),
            }),
            bracketStopOf: (order: Order) =>
              order.id.startsWith('m') && Number(order.id.slice(1)) % 2 === 1 ? null : undefined,
          };
          for (const edit of [
            { orderId: 'far', fromPrice: at(80), toPrice: at(96), reduceOnly: true },
            { orderId: 'full', fromPrice: at(95), toPrice: at(90), reduceOnly: true },
            { orderId: 'far', fromPrice: at(80), toPrice: at(75), reduceOnly: true },
            { orderId: 'sized', fromPrice: at(92.25), toPrice: at(96.5), reduceOnly: true },
          ]) {
            for (const mode of ['snap', 'refuse'] as const) {
              withinDragFrame(book, (counted) => decideStopEdit(counted, side, edit, mode));
            }
          }
          withinDragFrame(book, (counted) => decide(counted, marketOpening(0.01)));
        }
      });

      it(`${side}: half of an unheard fill held can lose more than all of it or none`, () => {
        // No position: a stop-limit for 0.5 at 99 limited at 50, whole stops at 95 and 60, and a reserved stopless buy for
        // 1 at 85 that may have filled unheard at 100.5. Held whole, the stop at 95 closes the half the stop-limit leaves
        // (28.0); resting whole, the stop at 60 closes it all (25.1). Half held, the stop-limit closes it at 50, the stop
        // at 95 fires on nothing, and the other half fills at 85 for the stop at 60 (37.8)
        const stops = [
          { id: 'limited', price: at(99), size: 0.5, limit: at(50) },
          { id: 'near', price: at(95), size: 'whole' as const },
          { id: 'far', price: at(60), size: 'whole' as const },
        ];
        const reserved = { id: 'reserved', price: at(85), size: 1, worst: at(100.5) };
        const venue = venueTruth({ stops, reserved: [reserved] });
        const walked = (unheard: number) =>
          walkVenue({
            isLong,
            fee: 0.0005,
            buffer: 0.0005,
            held: unheard > 0 ? [{ id: 'unheard', price: at(100.5), size: unheard }] : [],
            closed: 0.0005 * unheard * at(100.5),
            stops: [
              { price: at(99), size: 0.5, exit: at(50) },
              { price: at(95), size: 'whole', exit: exitAt(at(95)) },
              { price: at(60), size: 'whole', exit: exitAt(at(60)) },
            ],
            entries: unheard < 1 ? [{ id: 'reserved', price: at(85), size: 1 - unheard }] : [],
            mode: 'perOrder',
          }).loss;
        expect(walked(0.5)).toBeGreaterThan(Math.max(walked(0), walked(1)) + 5);
        expect(venue).toBeCloseTo(walked(0.5), 9);
        const book = enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 30 },
          orders: stopOrders(stops),
          extraEntries: [
            {
              side: entrySide,
              price: at(85),
              nativeSize: 1,
              marketFilled: false,
              stop: null,
              worstFill: { price: at(100.5), marketFilled: false },
            },
          ],
          farthestBrackets: record(side, at(60)),
        });
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeGreaterThanOrEqual(venue - 1e-6);
        expect(decide(book, marketOpening(0.01)).kind).toBe('refuse');
      });
    }

    describe('re-verdict B: round-6 books the count read finite beside an unbounded venue, each entry read at one set of terms', () => {
      // `R6_FLOOR`-shaped books (no position, about a market of 100) at seeds 8,100,001 and 1,000,001, as generated, and
      // each mirrored to the other side. The venue is unbounded in each; the count must read it so, and after any stop
      // edit it admits must still read the venue after it (TEAL-504)
      type Stop6 = {
        readonly id: string;
        readonly price: number;
        readonly size: number | 'whole';
        readonly limit?: number;
      };
      type Entry6 = {
        readonly id: string;
        readonly price: number;
        readonly size: number;
        readonly bracket: number | 'none' | 'unread';
        readonly worst?: number;
        readonly rest?: number;
      };
      type Book6 = {
        readonly name: string;
        readonly isLong: boolean;
        readonly maxLoss: number;
        readonly stops: readonly Stop6[];
        readonly entries: readonly Entry6[];
      };
      const generated: Book6[] = [
        {
          name: 'seed 8100001 run 1575',
          isLong: true,
          maxLoss: 1,
          stops: [
            { id: 'full2', price: 94, size: 'whole' },
            { id: 'full1', price: 87, size: 'whole' },
            { id: 'sized2', price: 93.5, size: 1, limit: 86.5 },
            { id: 'sized1', price: 98, size: 1 },
          ],
          entries: [
            { id: 'e3', price: 91.5, size: 1, bracket: 'unread' },
            { id: 'e2', price: 93.5, size: 1, bracket: 79.75 },
            { id: 'e1', price: 97.5, size: 0.1, bracket: 'none' },
          ],
        },
        {
          name: 'seed 8100001 run 4213',
          isLong: false,
          maxLoss: 5,
          stops: [
            { id: 'full2', price: 116, size: 'whole' },
            { id: 'full1', price: 109, size: 'whole' },
            { id: 'sized1', price: 112, size: 1 },
          ],
          entries: [
            { id: 'e2', price: 112.5, size: 0.1, bracket: 'unread' },
            { id: 'e1', price: 109, size: 0.5, bracket: 'unread' },
          ],
        },
        {
          name: 'seed 1000001 run 210',
          isLong: false,
          maxLoss: 5,
          stops: [
            { id: 'full2', price: 116, size: 'whole' },
            { id: 'full1', price: 109, size: 'whole' },
            { id: 'sized1', price: 110.5, size: 1 },
          ],
          entries: [
            { id: 'e3', price: 110.5, size: 0.1, bracket: 135.25 },
            { id: 'e2', price: 114.5, size: 1, bracket: 'none' },
            { id: 'e1', price: 105.5, size: 0.5, bracket: 130.25 },
          ],
        },
        {
          name: 'seed 1000001 run 14977',
          isLong: false,
          maxLoss: 20,
          stops: [
            { id: 'full2', price: 115, size: 'whole', limit: 119 },
            { id: 'full1', price: 112, size: 'whole' },
            { id: 'sized2', price: 110.5, size: 1, limit: 118.5 },
            { id: 'sized1', price: 110.5, size: 1, limit: 111.5 },
          ],
          entries: [
            { id: 'e2', price: 110.5, size: 0.1, bracket: 'unread', rest: 113 },
            { id: 'e1', price: 110.5, size: 0.5, bracket: 'none' },
          ],
        },
        {
          name: 'seed 1000001 run 18213',
          isLong: false,
          maxLoss: 5,
          stops: [
            { id: 'full2', price: 105, size: 'whole', limit: 111 },
            { id: 'full1', price: 111, size: 'whole' },
            { id: 'sized2', price: 104.5, size: 1, limit: 109.5 },
            { id: 'sized1', price: 103.5, size: 2 },
          ],
          entries: [
            { id: 'e2', price: 104.5, size: 0.1, bracket: 117.25, rest: 105 },
            { id: 'e1', price: 105, size: 0.1, bracket: 'unread' },
          ],
        },
        {
          name: 'seed 1000001 run 27479',
          isLong: true,
          maxLoss: 50,
          stops: [
            { id: 'full2', price: 95, size: 'whole' },
            { id: 'full1', price: 85, size: 'whole' },
            { id: 'sized1', price: 96, size: 1, limit: 89 },
          ],
          entries: [
            { id: 'e2', price: 98.5, size: 0.1, bracket: 60.75, rest: 95 },
            { id: 'e1', price: 87.5, size: 0.1, bracket: 'none' },
          ],
        },
        {
          name: 'seed 1000001 run 31071',
          isLong: false,
          maxLoss: 1,
          stops: [
            { id: 'full2', price: 115, size: 'whole' },
            { id: 'full1', price: 115, size: 'whole' },
            { id: 'sized1', price: 102, size: 2, limit: 108 },
          ],
          entries: [
            { id: 'e3', price: 102, size: 0.5, bracket: 137.25 },
            { id: 'e2', price: 109.5, size: 0.5, bracket: 'unread' },
            { id: 'e1', price: 119.5, size: 0.1, bracket: 'unread', rest: 123 },
          ],
        },
      ];
      const flip = (price: number) => 200 - price;
      const mirrored = (b: Book6): Book6 => ({
        ...b,
        isLong: !b.isLong,
        stops: b.stops.map((s) => ({
          ...s,
          price: flip(s.price),
          ...(s.limit === undefined ? {} : { limit: flip(s.limit) }),
        })),
        entries: b.entries.map((e) => ({
          ...e,
          price: flip(e.price),
          ...(typeof e.bracket === 'number' ? { bracket: flip(e.bracket) } : {}),
          ...(e.worst === undefined ? {} : { worst: flip(e.worst) }),
          ...(e.rest === undefined ? {} : { rest: flip(e.rest) }),
        })),
      });
      const sideOf = (b: Book6) => (b.isLong ? LONG : SHORT);
      const recordOf = (b: Book6) => (b.isLong ? 60 : 140);
      const bookOf = (b: Book6) => {
        const extras = b.entries.filter((e) => e.worst !== undefined || e.rest !== undefined);
        const rows = b.entries.filter((e) => !extras.includes(e));
        return {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: b.maxLoss },
            orders: [
              ...b.stops.map((s) =>
                stopOrder(sideOf(b), s.price, s.size === 'whole' ? 0 : s.size, {
                  id: s.id,
                  ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
                }),
              ),
              ...rows.map((e) =>
                limitEntry(sideOf(b), e.price, e.size, {
                  id: e.id,
                  ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
                }),
              ),
            ],
            extraEntries: extras.map((e): EnforcedRiskWorkingEntry => ({
              id: e.id,
              side: b.isLong ? OrderSide.Buy : OrderSide.Sell,
              price: e.price,
              nativeSize: e.size,
              marketFilled: false,
              ...(typeof e.bracket === 'number'
                ? { stop: e.bracket }
                : e.bracket === 'none'
                  ? { stop: null }
                  : { bracketUnread: true as const }),
              ...(e.worst === undefined ? {} : { worstFill: { price: e.worst, marketFilled: false } }),
              ...(e.rest === undefined ? {} : { latestRest: e.rest }),
            })),
            farthestBrackets: record(sideOf(b), recordOf(b)),
          }),
          bracketStopOf: (order: Order) =>
            rows.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
        };
      };
      /** The round-6 venue truth, each entry also split half and half between two of its sets of terms. */
      const truthOf = (b: Book6) => {
        const after = (x: number, y: number) => (b.isLong ? x < y : x > y);
        const exitAt = (price: number) => price * (b.isLong ? 1 - 0.0005 : 1 + 0.0005);
        const live = b.stops
          .filter((s) => !(s.limit !== undefined && after(s.price, s.limit)))
          .map((s) => ({
            price: s.price,
            size: s.size,
            exit: s.limit !== undefined && after(s.limit, exitAt(s.price)) ? s.limit : exitAt(s.price),
          }));
        const options = b.entries.map((e) =>
          reservationWorlds({
            id: e.id,
            shape: 'older',
            price: e.price,
            size: e.size,
            ...(e.worst === undefined ? {} : { worst: e.worst }),
            ...(e.rest === undefined ? {} : { rest: e.rest }),
          }).flatMap((part) =>
            (e.bracket === 'unread'
              ? [undefined, recordOf(b)]
              : [typeof e.bracket === 'number' ? e.bracket : undefined]
            ).map((bracket): VenuePart => ({
              entries: part.entries.map((entry) => (bracket === undefined ? entry : { ...entry, bracket })),
              lots: part.lots,
              brackets: bracket === undefined ? [] : part.lots.map((lot) => ({ price: bracket, size: lot.size })),
            })),
          ),
        );
        let combos: VenuePart[][] = [[]];
        for (const option of options) combos = combos.flatMap((chosen) => option.map((part) => [...chosen, part]));
        let worst = 0;
        for (const chosen of combos) {
          const lots = chosen.flatMap((part) => part.lots);
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
            for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
              const walked = walkVenue({
                isLong: b.isLong,
                fee: 0.0005,
                buffer: 0.0005,
                held: lots,
                closed: lots.reduce((total, lot) => total + 0.0005 * lot.size * lot.price, 0),
                stops: live,
                brackets: chosen.flatMap((part) => part.brackets),
                entries: chosen.flatMap((part) => part.entries),
                mode,
                dropOnFlat,
              });
              worst = Math.max(worst, walked.loss);
              if (worst === Infinity) return worst;
            }
          }
        }
        return worst;
      };
      for (const book of generated.flatMap((b) => [b, mirrored(b)])) {
        it(`${book.name}, ${sideOf(book)}`, () => {
          const side = sideOf(book);
          expect(truthOf(book)).toBe(Infinity);
          expect(readEnforcedRiskBudget(bookOf(book), side)?.committedLoss).toBe(Infinity);
          const away = (price: number, by: number) => price + (book.isLong ? by : -by);
          for (const stop of book.stops) {
            for (const by of [-3, -2, -1, -0.5, 0.5, 1, 2, 3]) {
              const toPrice = away(stop.price, by);
              if (!(book.isLong ? toPrice < 99.5 : toPrice > 100.5)) continue;
              for (const mode of ['refuse', 'snap'] as const) {
                const edit = {
                  orderId: stop.id,
                  fromPrice: stop.price,
                  toPrice,
                  fromNativeSize: stop.size,
                  toNativeSize: stop.size,
                  reduceOnly: true,
                };
                const decision = decideStopEdit(bookOf(book), side, edit, mode);
                if (decision.kind === 'refuse') continue;
                const moved = {
                  ...book,
                  stops: book.stops.map((s) =>
                    s === stop ? { ...s, price: decision.kind === 'snap' ? decision.price : toPrice } : s,
                  ),
                };
                const counted = readEnforcedRiskBudget(bookOf(moved), side)?.committedLoss as number;
                const truth = truthOf(moved);
                if (truth === Infinity ? counted !== Infinity : counted < truth - 1e-6) {
                  throw new Error(
                    `${JSON.stringify(edit)} (${decision.kind}): the gate counts ${counted}, true ${truth}`,
                  );
                }
              }
            }
          }
        });
      }

      describe('re-verdict A B1: books whose worlds ran past the search, each held below the market', () => {
        // A reserved entry held from the start below the market fills on the profit side of the stops that close it: the
        // bound past `MAX_TERM_WORLDS` held it in full at its worst fill, and that gain offset real loss. Repro 1 counted
        // 15.013 against a venue of 18.854 (wholly at its older terms 85.53, 0.3 closes at 35.5 and 0.5 at 78); repro 2
        // counted 2.918 against about 5.6, and each of its reservations alone read more than both together
        const finite: Book6[] = [
          {
            name: 'repro 1',
            isLong: true,
            maxLoss: 17,
            stops: [
              { id: 'full2', price: 77, size: 'whole' },
              { id: 'full1', price: 78, size: 'whole' },
              { id: 'sized1', price: 92.125, size: 0.35, limit: 73.5 },
              { id: 'sized2', price: 98.125, size: 1.05 },
              { id: 'sized3', price: 83.375, size: 0.3, limit: 35.5 },
            ],
            entries: [{ id: 'r1', price: 81.0625, size: 0.8, bracket: 'none', rest: 85.53125, worst: 85.53125 }],
          },
          {
            name: 'repro 2',
            isLong: true,
            maxLoss: 5,
            stops: [
              { id: 'full2', price: 78, size: 'whole' },
              { id: 'full1', price: 87, size: 'whole' },
              { id: 'sized1', price: 89.125, size: 0.95 },
              { id: 'sized2', price: 96.125, size: 0.1, limit: 59.5 },
              { id: 'sized3', price: 94.375, size: 0.25 },
            ],
            entries: [
              { id: 'r1', price: 79.5625, size: 1, bracket: 'none', worst: 79.59375 },
              { id: 'r2', price: 93.625, size: 0.15, bracket: 'none', worst: 97.03125 },
            ],
          },
          {
            // half filled unheard at 90 and half resting at 87 loses about 20.5; the bound took a gain on the held half
            // at 98. Five small reservations make 64 whole placements, past the budget before any split is walked
            name: 'review thread on the bound',
            isLong: true,
            maxLoss: 20,
            stops: [
              { id: 'sized1', price: 99, size: 0.5, limit: 50 },
              { id: 'full1', price: 98, size: 'whole' },
              { id: 'full2', price: 86, size: 'whole' },
            ],
            entries: [
              { id: 'r1', price: 87, size: 1, bracket: 'none', worst: 90 },
              ...[91, 92, 93, 94, 95].map((price, i): Entry6 => ({
                id: `s${i + 1}`,
                price,
                size: 0.001,
                bracket: 'none',
                worst: price + 0.5,
              })),
            ],
          },
        ];
        for (const book of finite.flatMap((b) => [b, mirrored(b)])) {
          // Up to 4.5 s on CI, too close to Vitest's default of 5 s
          it(`${book.name}, ${sideOf(book)}`, { timeout: 30_000 }, () => {
            const side = sideOf(book);
            const truth = truthOf(book);
            expect(truth).toBeGreaterThan(book.maxLoss);
            expect(truth).toBeLessThan(Infinity);
            expect(readEnforcedRiskBudget(bookOf(book), side)?.committedLoss).toBeGreaterThanOrEqual(truth - 1e-6);
            const opening = book.isLong ? marketBuy(100, 0.05) : marketSell(100, 0.05);
            expect(decide(bookOf(book), opening).kind).toBe('refuse');
          });
        }

        it('property: a reservation held below the market beside sized stops and far limits counts no less than the venue', () => {
          // Repro 1's shape at random: flat, two whole stops, three sized ones (some limited far past their trigger) and
          // one or two stopless reservations that may have filled unheard below the market or rest at older terms. A
          // single entry with three places past a few sized stops walks more than `MAX_TERM_WORLDS` worlds, so some
          // books end in the bound past it
          const RUNS = Number(process.env.B1_HELD_RUNS ?? 400);
          const SEED = Number(process.env.B1_HELD_SEED ?? 9_100_001);
          let checked = 0;
          for (let run = 0; run < RUNS; run++) {
            const random = seededRandom(run + SEED);
            const pick = (n: number) => Math.floor(random() * n);
            const eighth = (from: number, span: number) => from + pick(span * 8) / 8;
            const stops: Stop6[] = [
              { id: 'full2', price: eighth(76, 4), size: 'whole' },
              { id: 'full1', price: eighth(78, 10), size: 'whole' },
              ...[1, 2, 3].map((i): Stop6 => ({
                id: `sized${i}`,
                price: eighth(82, 17),
                size: (1 + pick(21)) * 0.05,
                ...(random() < 0.4 ? { limit: eighth(30, 45) } : {}),
              })),
            ];
            const entries: Entry6[] = Array.from({ length: 1 + pick(2) }, (_, i) => {
              const price = eighth(79, 18);
              const worst = random() < 0.8 ? Math.min(99.5, price + pick(40) / 8) : undefined;
              // older terms worse than its own carry their fill as `worstFill` (`withReservations`); better ones rest later
              const rest = random() < 0.6 ? (worst ?? Math.max(60, price - pick(40) / 8)) : undefined;
              return {
                id: `r${i + 1}`,
                price,
                size: (1 + pick(20)) * 0.05,
                bracket: 'none',
                ...(worst === undefined ? {} : { worst }),
                ...(rest === undefined ? {} : { rest }),
              };
            });
            const long: Book6 = { name: `run ${run}`, isLong: true, maxLoss: 50, stops, entries };
            for (const book of [long, mirrored(long)]) {
              const truth = truthOf(book);
              const counted = readEnforcedRiskBudget(bookOf(book), sideOf(book))?.committedLoss as number;
              if (truth === Infinity ? counted !== Infinity : counted < truth - 1e-6) {
                throw new Error(`${book.name}, ${sideOf(book)}: the gate counts ${counted}, true ${truth}`);
              }
              if (Number.isFinite(truth)) checked++;
            }
          }
          expect(checked).toBeGreaterThan(RUNS / 2);
        }, 120_000);
      });
    });
  });

  describe('TEAL-491 review: fills in part and the order of fills at once', () => {
    // no fee and no buffer, long or short about a market of 100
    const feeless = { ...market, takerFee: 0 };
    for (const { side } of sides) {
      const isLong = side === LONG;
      const at = (x: number) => (isLong ? x : 200 - x);
      const send = (size: number, attachedStop: number) =>
        isLong ? marketBuy(100, size, { attachedStop }) : marketSell(100, size, { attachedStop });
      const inFlight = (nativeSize: number, stop: number) => ({
        side: isLong ? OrderSide.Buy : OrderSide.Sell,
        price: 100,
        nativeSize,
        marketFilled: true,
        stop,
      });
      /** The venue's worst over every mode and drop, each set of brackets in place from the start in every order. */
      const venue = (
        held: readonly VenueLot[],
        stops: readonly VenueStop[],
        brackets: readonly { price: number; size: number }[],
        entries: readonly VenueEntry[] = [],
      ) => {
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++)
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const)
            for (const order of orderings(brackets))
              for (const dropOnFlat of [false, 'brackets', 'all'] as const)
                worst = Math.max(
                  worst,
                  walkVenue({
                    isLong,
                    fee: 0,
                    buffer: 0,
                    held,
                    stops,
                    brackets: order,
                    entries: entries.filter((_, i) => mask & (1 << i)),
                    mode,
                    dropOnFlat,
                  }).loss,
                );
        return worst;
      };

      it(`${side}: only position-scoped stops drop on flat, including partial sized-stop replacement`, () => {
        const world = {
          isLong,
          fee: 0,
          buffer: 0,
          held: [
            { size: 1, price: 100, id: 'held' },
            { size: 1, price: 100, id: 'opening' },
          ],
          stops: [
            { price: at(70), size: 'whole' as const, exit: at(70) },
            { price: at(95), size: 2, exit: at(95) },
            { price: at(80), size: 1, exit: at(80) },
          ],
          brackets: [{ price: at(70), size: 1 }],
          entries: [{ id: 'bare', price: at(90), size: 1 }],
          dropOnFlat: 'brackets' as const,
        };
        expect(
          ['perOrder', 'wholeStops', 'everyStop'].map(
            (mode) => walkVenue({ ...world, mode: mode as 'perOrder' | 'wholeStops' | 'everyStop' }).loss,
          ),
        ).toEqual([20, 20, 80]);
        expect(walkVenue({ ...world, mode: 'wholeStops', mixed: true }).loss).toBe(Infinity);
        expect(walkVenue({ ...world, mode: 'wholeStops', dropOnFlat: 'all' }).loss).toBe(20);
      });

      it(`${side}: the oracle prices tied terminal stops by their worst exit while preserving stranded IDs`, () => {
        const world = walkVenue({
          isLong,
          fee: 0,
          buffer: 0,
          held: [100, 110, 120].map((price, i) => ({ size: 1, price: at(price), id: `held${i}` })),
          stops: [
            { price: at(95), size: 0.5, exit: at(80) },
            { price: at(95), size: 1, exit: at(70) },
          ],
          entries: [],
          mode: 'perOrder',
        });
        expect(world.loss).toBe(Infinity);
        expect(world.closed).toBe(45);
        expect([...world.stranded].sort()).toEqual(['held1', 'held2']);
      });

      it(`${side}: the oracle keeps the existing cutoff for distinct dust lots`, () => {
        for (const partial of [undefined, 0.001]) {
          const world = { isLong, fee: 0, buffer: 0, stops: [], entries: [], mode: 'perOrder' as const, partial };
          const distinct = walkVenue({ ...world, held: ['a', 'b'].map((id) => ({ id, price: 100, size: 7.5e-10 })) });
          expect(distinct.loss).toBe(0);
          expect([...distinct.stranded]).toEqual([]);
          const same = walkVenue({ ...world, held: ['a', 'a'].map((id) => ({ id, price: 100, size: 7.5e-10 })) });
          expect(same.loss).toBe(0);
          expect([...same.stranded]).toEqual([]);
        }
      });

      it(`${side}: the oracle compares a terminal loss bound in the original quantity units`, () => {
        const at = (value: number) => (isLong ? value : 200 - value);
        const world = {
          isLong,
          fee: 0,
          buffer: 0,
          held: [{ size: 1, price: 100, id: 'held' }],
          stops: [{ price: at(90), size: 'whole' as const, exit: at(90) }],
          entries: [{ id: 'entry', price: at(95), size: 1, bracket: at(70) }],
          mode: 'wholeStops' as const,
          mixed: true,
          partial: 0.001,
        };
        // The first one-lot Full world loses 30.025; the complete fill loses 55, past the bound of 40.
        expect(walkVenue(world).loss).toBeCloseTo(55, 9);
        expect(walkVenue({ ...world, lossOnly: true, lossLimit: 40 }).loss).toBeGreaterThan(40);
      });

      it(`${side}: opening run 80 remains bounded when standalone and Partial stops survive a flat`, () => {
        const shortPrice = (price: number) => (isLong ? 200 - price : price);
        const reservation: Reservation504 = {
          id: 'r1',
          shape: 'unheard',
          price: shortPrice(133),
          size: 1,
          worst: shortPrice(129),
          bracket: shortPrice(138),
        };
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 300 },
            positions: [openPosition(side, 2, 100, market)],
            orders: [
              stopOrder(side, shortPrice(133), 0),
              stopOrder(side, shortPrice(115), 0),
              limitEntry(side, shortPrice(116), 0.5, { id: 'e1' }),
            ],
            farthestBrackets: record(side, shortPrice(138)),
            extraEntries: reservedEntries(reservation, isLong ? OrderSide.Buy : OrderSide.Sell, isLong),
          }),
          bracketStopOf: (order: Order) => (order.id === 'e1' ? null : undefined),
        };
        // Master and the revised gate both admit this control; cancelling its standalone/Partial stops was spurious.
        const decision = decide(book, isLong ? marketBuy(100, 1) : marketSell(100, 1));
        expect(decision.kind).toBe('fits');
        if (decision.kind !== 'fits') return;
        let loss = 0;
        const fill = 100 * (isLong ? 1 + 0.0005 : 1 - 0.0005);
        for (const terms of reservationWorlds(reservation))
          for (const opened of [0.001, 0.5, 1])
            for (const kept of [false, true])
              for (const dropOnFlat of [false, 'brackets', 'all'] as const)
                loss = Math.max(
                  loss,
                  walkVenue({
                    isLong,
                    fee: 0.0005,
                    buffer: 0.0005,
                    held: [
                      { size: 2, price: 100, id: 'held' },
                      ...terms.lots,
                      { size: opened, price: fill, id: 'opening' },
                    ],
                    closed: 0.0005 * (opened * fill + terms.lots.reduce((sum, lot) => sum + lot.size * lot.price, 0)),
                    stops: [133, 115].map((price) => ({
                      price: shortPrice(price),
                      size: 'whole' as const,
                      exit: shortPrice(price) * (isLong ? 0.9995 : 1.0005),
                    })),
                    brackets: terms.brackets,
                    entries: [...terms.entries, ...(kept ? [{ id: 'e1', price: shortPrice(116), size: 0.5 }] : [])],
                    mode: 'wholeStops',
                    mixed: true,
                    partial: 0.001,
                    dropOnFlat,
                  }).loss,
                );
        expect(loss).toBeLessThanOrEqual(300);
        if (!isLong) expect(decision.committedLoss).toBeCloseTo(134.81463, 8);
      });

      it(`${side}: edit run 1250 counts a partial resting fill flattened before a stopless entry`, () => {
        const price = (value: number) => (isLong ? value : 120_000 - value);
        const world = {
          isLong,
          fee: 0.0005,
          buffer: 0.0005,
          held: [{ size: 0.02, price: 60_000, id: 'held' }],
          stops: [
            { price: price(59_925), size: 'whole' as const, exit: price(59_925) * (isLong ? 0.9995 : 1.0005) },
            { price: price(58_090), size: 'whole' as const, exit: price(58_090) * (isLong ? 0.9995 : 1.0005) },
            { price: price(58_990), size: 0.014, exit: price(58_990) * (isLong ? 0.9995 : 1.0005) },
          ],
          entries: [
            { id: 'bracketed', price: price(59_090), size: 0.02, bracket: price(58_190) },
            { id: 'stopless', price: price(58_840), size: 0.01 },
          ],
          mode: 'wholeStops' as const,
          dropOnFlat: 'all' as const,
        };
        expect(walkVenue(world).loss).toBeLessThan(100);
        expect(walkVenue({ ...world, partial: 0.001 }).loss).toBe(Infinity);
        const book = {
          ...enforcedRiskBook({
            positions: [openPosition(side, 0.02, 60_000)],
            orders: [
              stopOrder(side, price(59_925), 0),
              stopOrder(side, price(58_090), 0),
              stopOrder(side, price(58_990), 0.014),
              limitEntry(side, price(59_090), 0.02, { id: 'bracketed', stopLoss: price(58_190) }),
              limitEntry(side, price(58_840), 0.01, { id: 'stopless' }),
            ],
            farthestBrackets: record(side, price(58_190)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'stopless' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        expect(decide(book, isLong ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001)).kind).toBe('refuse');
      });

      it(`${side}: edit run 1292 includes a Full bracket beside only sized venue stops`, () => {
        const price = (value: number) => (isLong ? 120_000 - value : value);
        const stops = [
          { price: price(60_520), size: 0.014, exit: price(62_709) },
          { price: price(61_040.75), size: 0.036, exit: price(61_743.75) },
          { price: price(61_089.75), size: 0.021, exit: price(61_599.75) },
        ];
        const world = {
          isLong,
          fee: 0.0005,
          buffer: 0.0005,
          held: [{ size: 0.024, price: 60_000, id: 'held' }],
          stops,
          entries: [
            { id: 'e1', price: price(60_520), size: 0.021, bracket: price(61_417.25) },
            { id: 'e2', price: price(61_040.75), size: 0.015 },
          ],
          mode: 'wholeStops' as const,
          dropOnFlat: 'all' as const,
        };
        expect(Number.isFinite(walkVenue(world).loss)).toBe(true);
        expect(Number.isFinite(walkVenue({ ...world, mode: 'everyStop' }).loss)).toBe(true);
        expect(walkVenue({ ...world, mixed: true }).loss).toBe(Infinity);
        const book = enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 200 },
          positions: [openPosition(side, 0.024, 60_000)],
          orders: [
            ...stops.map((stop) =>
              stopOrder(side, stop.price, stop.size, { extra: { conditionalOrderPrice: stop.exit } }),
            ),
            limitEntry(side, price(60_520), 0.021, { id: 'e1', stopLoss: price(61_417.25) }),
            limitEntry(side, price(61_040.75), 0.015, { id: 'e2' }),
          ],
          farthestBrackets: record(side, price(61_417.25)),
        });
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        expect(decide(book, isLong ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001)).kind).toBe('refuse');
      });

      it(`${side}: TEAL-528 bounds position-stop cancellation past the term-world limit`, () => {
        const at = (value: number) => (isLong ? value : 200 - value);
        const stops = [
          { price: at(94), size: 0.5, exit: at(94), position: true as const },
          { price: at(86), size: 1.5, exit: at(86), position: true as const },
          { price: at(58), size: 1.5, exit: at(58), position: true as const },
          { price: at(68), size: 2, exit: at(10) },
          { price: at(52), size: 2, exit: at(52) },
        ];
        const entries = [
          { price: 93.2, latestRest: 65.2, nativeSize: 1 },
          { price: 98.2, latestRest: 83.2, nativeSize: 0.2 },
          ...Array.from({ length: 4 }, () => ({ price: 75.4, latestRest: 75.2, nativeSize: 0.001 })),
        ].map((entry, i) => ({
          ...entry,
          id: `terms-${i}`,
          price: at(entry.price),
          latestRest: at(entry.latestRest),
          side: isLong ? OrderSide.Buy : OrderSide.Sell,
          marketFilled: false,
          stop: null,
        }));
        const book = enforcedRiskBook({
          market: { ...market, takerFee: 0 },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 80 },
          positions: [openPosition(side, 0.5, 100)],
          orders: stops.map((stop) =>
            stopOrder(side, stop.price, stop.size, {
              extra: {
                conditionalOrderPrice: stop.exit,
                stopScope: stop.position ? OrderStopScope.Position : OrderStopScope.Standalone,
              },
            }),
          ),
          extraEntries: entries,
        });
        const pathLoss = walkVenue({
          isLong,
          fee: 0,
          buffer: 0,
          held: [{ size: 0.5, price: 100, id: 'held' }],
          stops,
          entries: entries.map((entry, i) => ({
            id: entry.id,
            price: i === 0 ? entry.price : entry.latestRest,
            size: entry.nativeSize,
          })),
          mode: 'perOrder',
          dropOnFlat: 'all',
        }).loss;
        // The first stop closes the held lot; the surviving stop-limit closes every later fill.
        const closedLoss = 0.5 * (100 - 94) + (93.2 - 10) + 0.2 * (83.2 - 10) + 0.004 * (75.2 - 10);
        expect(pathLoss).toBeCloseTo(closedLoss, 8);
        expect(pathLoss).toBeCloseTo(101.1008, 8);
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBeGreaterThanOrEqual(pathLoss - 1e-8);
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        const candidate = isLong ? marketBuy(100, 0.001) : marketSell(100, 0.001);
        expect(decide(book, candidate).kind).toBe('refuse');
        expect(maxLossStopPrice(book, side, book.orders[1].id)).toBeNull();

        const standalone = {
          ...book,
          orders: book.orders.map((order) => ({
            ...order,
            extra: { ...order.extra, stopScope: OrderStopScope.Standalone },
          })),
        };
        expect(readEnforcedRiskBudget(standalone, side)?.committedLoss).toBeCloseTo(66.0032, 8);
        expect(decide(standalone, candidate).kind).toBe('fits');

        // Only the first entry has alternate terms: every world fits within the search limit.
        const exhaustive = {
          ...book,
          policy: { ...book.policy, maxLoss: { kind: 'amount' as const, value: 200 } },
          extraEntries: entries.map((entry, i) =>
            i === 0 ? entry : { ...entry, price: entry.latestRest, latestRest: undefined },
          ),
        };
        const counted = readEnforcedRiskBudget(exhaustive, side)?.committedLoss as number;
        expect(counted).toBeGreaterThanOrEqual(pathLoss - 1e-8);
        expect(counted).toBeLessThan(Infinity);
        expect(decide(exhaustive, candidate).kind).toBe('fits');
      });

      it.each([
        { mode: 'Full', scope: OrderStopScope.Position, size: 0 },
        { mode: 'Partial', scope: OrderStopScope.Position, size: 1 },
        { mode: 'standalone', scope: OrderStopScope.Standalone, size: 0 },
      ] as const)(`${side}: TEAL-528 respects $mode stop cancellation on flat`, ({ scope, size }) => {
        const at = (value: number) => (isLong ? value : 200 - value);
        const world = {
          isLong,
          fee: 0,
          buffer: 0,
          held: [{ size: 1, price: 100, id: 'held' }],
          stops: [
            {
              price: at(80),
              size: size === 0 ? ('whole' as const) : size,
              exit: at(80),
              ...(scope === 'position' ? { position: true as const } : {}),
            },
            { price: at(95), size: 1, exit: at(95) },
          ],
          entries: [{ id: 'bare', price: at(90), size: 1 }],
          mode: 'perOrder' as const,
          dropOnFlat: 'all' as const,
        };
        const afterLoss = walkVenue(world).loss;
        expect(afterLoss).toBe(scope === 'position' ? Infinity : 15);
        expect(walkVenue({ ...world, dropOnFlat: false }).loss).toBe(afterLoss);
        const book = {
          ...enforcedRiskBook({
            market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } },
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 1, 100)],
            orders: [
              stopOrder(side, at(80), size, { id: 'full', extra: { stopScope: scope } }),
              stopOrder(side, at(85), 1, { id: 'sized', extra: { stopScope: OrderStopScope.Standalone } }),
              limitEntry(side, at(90), 1, { id: 'bare' }),
            ],
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        const decision = decideStopEdit(
          book,
          side,
          {
            orderId: 'sized',
            fromPrice: at(85),
            toPrice: at(95),
            fromNativeSize: 1,
            toNativeSize: 1,
            reduceOnly: true,
          },
          'refuse',
        );
        // Position-linked Full80 and Partial80 disappear on flat; standalone80 survives to close bare90.
        expect(decision.kind).toBe(scope === 'position' ? 'refuse' : 'allow');
        if (decision.kind === 'allow') expect(afterLoss).toBeLessThanOrEqual(100);
        const after = {
          ...book,
          orders: book.orders.map((order) => (order.id === 'sized' ? { ...order, price: at(95) } : order)),
        };
        expect(readEnforcedRiskBudget(after, side)?.committedLoss).toBe(afterLoss);
        const flat = { ...after, positions: [], orders: after.orders.filter((order) => order.id !== 'sized') };
        expect(readEnforcedRiskBudget(flat, side)?.committedLoss).toBe(scope === 'position' ? Infinity : 10);
      });

      it(`${side}: TEAL-528 a normalized Partial stop keeps its sized coverage`, () => {
        const at = (value: number) => (isLong ? value : 200 - value);
        const book = enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 2, 100)],
          // Bybit closeOnTrigger=true normalizes to reduceOnly=true and close=false for Partial.
          orders: [stopOrder(side, at(80), 1, { close: false, extra: { stopScope: OrderStopScope.Position } })],
        });
        const candidate = isLong ? marketBuy(100, 1) : marketSell(100, 1);
        expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
        expect(decide(book, candidate).kind).toBe('refuse');
        const whole = {
          ...book,
          orders: [stopOrder(side, at(80), 0, { close: true, extra: { stopScope: OrderStopScope.Position } })],
        };
        expect(readEnforcedRiskBudget(whole, side)?.committedLoss).toBe(40);
        expect(decide(whole, candidate)).toMatchObject({ kind: 'fits', committedLoss: 60 });
        const covered = {
          ...book,
          orders: [
            stopOrder(side, at(95), 1, { close: false, extra: { stopScope: OrderStopScope.Position } }),
            stopOrder(side, at(80), 0, { close: true, extra: { stopScope: OrderStopScope.Position } }),
            limitEntry(side, at(90), 1, { id: 'bare' }),
          ],
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        expect(readEnforcedRiskBudget(covered, side)?.committedLoss).toBe(35);
        expect(decide(covered, candidate)).toMatchObject({ kind: 'fits', committedLoss: 55 });
      });

      it.each([OrderStopScope.Position, OrderStopScope.Standalone] as const)(
        `${side}: TEAL-528 flat %s stop cannot inherit hypothetical market size`,
        (scope) => {
          const at = (value: number) => (isLong ? value : 200 - value);
          const book = enforcedRiskBook({
            market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 1, price: 0.01 } },
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [],
            orders: [stopOrder(side, at(80), 0, { extra: { stopScope: scope } })],
          });
          const candidate = isLong ? marketBuy(100, 1) : marketSell(100, 1);
          const positionScoped = scope === OrderStopScope.Position;
          expect(readEnforcedRiskBudget(book, side)?.stopState).toBe(positionScoped ? 'none' : 'fully');
          expect(decide(book, candidate).kind).toBe(positionScoped ? 'refuse' : 'fits');
          const reserved = withReservations(
            book,
            reserveSend(NO_RESERVATIONS, {
              sendId: 'market',
              clientIds: ['market'],
              account: 'scope-account',
              symbol: 'BTCUSDT',
              side: candidate.side,
              leg: 'net',
              price: 100,
              nativeSize: 1,
              marketFilled: true,
              bracketStop: null,
            }),
            'scope-account',
            'BTCUSDT',
          );
          expect(readEnforcedRiskBudget(reserved, side)?.committedLoss).toBe(positionScoped ? Infinity : 20);
          expect(decide(reserved, candidate).kind).toBe(positionScoped ? 'refuse' : 'fits');
          const held = { ...book, positions: [openPosition(side, 1, 100)] };
          expect(decide(held, candidate)).toMatchObject({ kind: 'fits', committedLoss: 40 });
        },
      );

      it.each([90, 97])(
        `${side}: a Full bracket needs its establishing fill before a sized flatten (entry %s)`,
        (entry) => {
          const at = (value: number) => (isLong ? value : 200 - value);
          const world = {
            isLong,
            fee: 0,
            buffer: 0,
            held: [{ size: 1, price: 100, id: 'held' }],
            stops: [95, 80].map((price) => ({ price: at(price), size: 1, exit: at(price) })),
            entries: [
              { id: 'bracketed', price: at(entry), size: 1, bracket: at(70) },
              { id: 'unread', price: at(entry === 90 ? 85 : 90), size: 1 },
            ],
            mode: 'wholeStops' as const,
            partial: 0.001,
            dropOnFlat: 'all' as const,
          };
          expect(Number.isFinite(walkVenue(world).loss)).toBe(true);
          const book = enforcedRiskBook({
            market: { ...LINEAR_BTCUSDT, takerFee: 0 },
            bufferBps: 0,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 1, 100)],
            orders: [
              ...world.stops.map((stop) => stopOrder(side, stop.price, stop.size)),
              limitEntry(side, at(entry), 1, { id: 'bracketed', stopLoss: at(70) }),
              limitEntry(side, world.entries[1].price, 1, { id: 'unread' }),
            ],
            farthestBrackets: record(side, at(70)),
          });
          const budget = readEnforcedRiskBudget(book, side);
          expect(budget?.entriesBeyondLastStop).toBe(0);
          // At 97 the per-order walk already reads partial protection on master; neither control invents a new flat.
          if (entry === 90) expect(budget?.committedLoss).toBe(65);
        },
      );

      it.each([1.2, 1.5, 1.9])(`${side}: an opening protected only at full fill refuses (sized stop %s)`, (sized) => {
        // long 1 @ 100, a sized stop for 1.5 at 98, a whole stop at 90 and a stopless buy for 1 at 95, max loss 100. A
        // market buy for 1 stopped at 90 that fills wholly leaves 0.5 open past the sized stop, which its stop closes
        // with the buy. Filled 0.5, its stop replaces the whole stop and the sized stop flattens the trade: the stop
        // goes with the position and the buy fills with nothing to close it
        const book = {
          ...enforcedRiskBook({
            market: feeless,
            bufferBps: 0,
            maxLoss: { kind: 'amount', value: 100 },
            referencePrice: 100,
            positions: [openPosition(side, 1, 100, feeless)],
            orders: [
              stopOrder(side, at(98), sized, { id: 'sized' }),
              stopOrder(side, at(90), 0, { id: 'whole' }),
              limitEntry(side, at(95), 1, { id: 'bare' }),
            ],
            farthestBrackets: record(side, at(90)),
          }),
          bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
        };
        const filled = (size: number) =>
          venue(
            [
              { size: 1, price: 100, id: 'held' },
              { size, price: 100, id: 'opening' },
            ],
            [
              { price: at(98), size: sized, exit: at(98) },
              { price: at(90), size: 'whole', exit: at(90) },
            ],
            [{ price: at(90), size }],
            [{ id: 'bare', price: at(95), size: 1 }],
          );
        // the control: the whole fill alone stays within the max loss, which is all the listing priced
        expect(filled(1)).toBeCloseTo(25, 9);
        expect(filled(Math.min(0.5, sized - 1))).toBe(Infinity);
        expect(filled(0.001)).toBe(Infinity);
        expect(decide(book, send(1, at(90)))).toMatchObject({ kind: 'refuse' });
      });

      it(`${side}: opening legs count toward the venue listing's entry bound`, () => {
        const book = enforcedRiskBook({
          market: feeless,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 20 },
          positions: [openPosition(side, 1, 100, feeless)],
          orders: [stopOrder(side, at(90), 0)],
        });
        const decision = decide(book, {
          side: isLong ? OrderSide.Buy : OrderSide.Sell,
          legs: Array.from({ length: 11 }, () => ({ price: 100, nativeSize: 1, marketFilled: true })),
        });
        expect(decision).toMatchObject({ kind: 'cap', availableSize: 1 });
      });

      it(`${side}: an opening beside a send in flight is priced in either order of the two`, () => {
        // long 1 @ 100 stopped at 90, a market buy for 1 in flight stopped at 80, max loss 45: a market buy for 1 stopped
        // at 95. In the order the reservations list them, its stop replaces the other's and the venue loses 25 at most.
        // Executed first, the buy in flight's stop at 80 governs all three lots: 60
        const book = enforcedRiskBook({
          market: feeless,
          bufferBps: 0,
          maxLoss: { kind: 'amount', value: 45 },
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, feeless)],
          orders: [stopOrder(side, at(90), 0, { id: 'whole' })],
          extraEntries: [inFlight(1, at(80))],
          farthestBrackets: record(side, at(80)),
        });
        const stops = [{ price: at(90), size: 'whole' as const, exit: at(90) }];
        const atOnce = (size: number, pending: number) => [
          { size: 1, price: 100, id: 'held' },
          ...(pending > 0 ? [{ size: pending, price: 100, id: 'pending' }] : []),
          { size, price: 100, id: 'opening' },
        ];
        const listedOrder = (size: number) => {
          let worst = 0;
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const)
            for (const dropOnFlat of [false, 'brackets', 'all'] as const)
              worst = Math.max(
                worst,
                walkVenue({
                  isLong,
                  fee: 0,
                  buffer: 0,
                  held: atOnce(size, 1),
                  stops,
                  brackets: [
                    { price: at(80), size: 1 },
                    { price: at(95), size },
                  ],
                  entries: [],
                  mode,
                  dropOnFlat,
                }).loss,
              );
          return worst;
        };
        const anyOrder = (size: number) =>
          Math.max(
            venue(atOnce(size, 0), stops, [{ price: at(95), size }]),
            ...[1, 0.5, 0.001].map((pending) =>
              venue(atOnce(size, pending), stops, [
                { price: at(80), size: pending },
                { price: at(95), size },
              ]),
            ),
          );
        // the control: in the reservations' order alone it looks within the max loss
        expect(listedOrder(1)).toBeCloseTo(25, 9);
        expect(anyOrder(1)).toBeCloseTo(60, 9);
        expect(
          walkVenue({
            isLong,
            fee: 0,
            buffer: 0,
            held: atOnce(1, 1),
            stops,
            brackets: [
              { price: at(80), size: 1 },
              { price: at(95), size: 1 },
            ],
            entries: [],
            mode: 'wholeStops',
            mixed: true,
            allBracketOrders: true,
          }).loss,
        ).toBeCloseTo(60, 9);
        const decision = decide(book, send(1, at(95)));
        expect(decision.kind).not.toBe('fits');
        if (decision.kind === 'cap') {
          expect(decision.availableSize).toBeLessThanOrEqual(0.25 + 1e-9);
          expect(anyOrder(decision.availableSize)).toBeLessThanOrEqual(45 + 1e-9);
        } else {
          expect(decision.kind).toBe('refuse');
        }
      });

      it(`${side}: a stop edit beside two sends in flight is held to either order of the two`, () => {
        // long 1 @ 100, a whole stop at 90, a sized stop for 1 at 92, market buys for 1 in flight stopped at 80 and at 95,
        // max loss 45. Where each buy's stop replaces the whole stops, moving the sized stop to 85 changes nothing while
        // the stop at 95 governs (15), the order the reservations list them in. Where the buy stopped at 80 executes
        // last, its stop governs every lot beside the sized stop: that world goes from 48 to 55
        const book = enforcedRiskBook({
          market: feeless,
          bufferBps: 0,
          maxLoss: { kind: 'amount', value: 45 },
          referencePrice: 100,
          positions: [openPosition(side, 1, 100, feeless)],
          orders: [stopOrder(side, at(90), 0, { id: 'whole' }), stopOrder(side, at(92), 1, { id: 'sized' })],
          extraEntries: [inFlight(1, at(80)), inFlight(1, at(95))],
          farthestBrackets: record(side, at(80)),
        });
        const replacing = (sized: number, last: number) =>
          walkVenue({
            isLong,
            fee: 0,
            buffer: 0,
            held: [
              { size: 1, price: 100, id: 'held' },
              { size: 1, price: 100, id: 'a' },
              { size: 1, price: 100, id: 'b' },
            ],
            stops: [
              { price: at(90), size: 'whole', exit: at(90) },
              { price: at(sized), size: 1, exit: at(sized) },
            ],
            brackets: [
              { price: at(175 - last), size: 1 },
              { price: at(last), size: 1 },
            ],
            entries: [],
            mode: 'wholeStops',
          }).loss;
        expect([replacing(92, 95), replacing(85, 95)]).toEqual([expect.closeTo(15, 9), expect.closeTo(15, 9)]);
        expect([replacing(92, 80), replacing(85, 80)]).toEqual([expect.closeTo(48, 9), expect.closeTo(55, 9)]);
        const edit = { orderId: 'sized', fromPrice: at(92), toPrice: at(85), reduceOnly: true };
        expect(decideStopEdit(book, side, edit, 'refuse')).toMatchObject({ kind: 'refuse' });
        const snapped = decideStopEdit(book, side, edit, 'snap');
        expect(snapped.kind).not.toBe('allow');
        if (snapped.kind === 'snap') {
          expect(replacing(isLong ? snapped.price : 200 - snapped.price, 80)).toBeLessThanOrEqual(48 + 1e-9);
        }
      });

      describe(`${side}: review A of #4223, at the default fee and buffer, max loss 100`, () => {
        const near = (x: number) => (isLong ? x : 120_000 - x);
        const BUFFER = 0.0005;
        const fill = 60_000 * (isLong ? 1 + BUFFER : 1 - BUFFER);
        const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
        const sendAt = (size: number, attachedStop: number) =>
          isLong ? marketBuy(60_000, size, { attachedStop }) : marketSell(60_000, size, { attachedStop });
        /** Every venue world, each bracket on its own scope, in every order, every fill whole or in part. */
        const worstOf = (
          held: readonly VenueLot[],
          stops: readonly VenueStop[],
          brackets: readonly { price: number; size: number }[],
          entries: readonly VenueEntry[],
        ) => {
          let worst = 0;
          for (let mask = 0; mask < 1 << entries.length; mask++)
            for (const mode of ['wholeStops'] as const)
              for (const order of orderings(brackets))
                for (const dropOnFlat of [false, 'brackets', 'all'] as const)
                  worst = Math.max(
                    worst,
                    walkVenue({
                      isLong,
                      fee: 0.0005,
                      buffer: BUFFER,
                      held,
                      closed: held.reduce(
                        (total, lot) => total + (lot.id === 'held' ? 0 : 0.0005 * lot.size * lot.price),
                        0,
                      ),
                      stops,
                      brackets: order,
                      entries: entries.filter((_, i) => mask & (1 << i)),
                      mode,
                      dropOnFlat,
                      partial: 0.001,
                      mixed: true,
                    }).loss,
                  );
          return worst;
        };

        it.each([
          { held: 0.02, pending: 0.05, opening: 0.1, far: 57_000, own: 59_900, minimumLoss: 500 },
          { held: 0.05, pending: 0.05, opening: 0.05, far: 58_000, own: 59_800, minimumLoss: 300 },
          { held: 0.01, pending: 0.1, opening: 0.1, far: 55_000, own: 59_950, minimumLoss: 1_000 },
        ])(
          'B1: the last in-flight bracket governs every lot ($held / $pending / $opening)',
          ({ held, pending, opening, far, own, minimumLoss }) => {
            const book = enforcedRiskBook({
              maxLoss: { kind: 'amount', value: 100 },
              positions: [openPosition(side, held, 60_000)],
              orders: [stopOrder(side, near(59_500), 0, { id: 'whole' })],
              extraEntries: [{ ...inFlight(pending, near(far)), price: 60_000 }],
              farthestBrackets: record(side, near(far)),
            });
            const lots = (size: number) => [
              { size: held, price: 60_000, id: 'held' },
              { size: pending, price: fill, id: 'pending' },
              { size, price: fill, id: 'opening' },
            ];
            const whole = [{ price: near(59_500), size: 'whole' as const, exit: exitAt(near(59_500)) }];
            const brackets = (size: number) => [
              { price: near(far), size: pending },
              { price: near(own), size },
            ];
            expect(worstOf(lots(opening), whole, brackets(opening), [])).toBeGreaterThan(minimumLoss);
            const decision = decide(book, sendAt(opening, near(own)));
            expect(decision.kind).not.toBe('fits');
            if (decision.kind === 'cap') {
              expect(
                worstOf(lots(decision.availableSize), whole, brackets(decision.availableSize), []),
              ).toBeLessThanOrEqual(100 + 1e-6);
            }
          },
        );

        it('B1: the original two-send stop-edit reproduction stays refused', () => {
          const book = enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.01, 60_000)],
            orders: [
              stopOrder(side, near(59_200), 0.06, { id: 'S0' }),
              stopOrder(side, near(59_400), 0.04, { id: 'S1' }),
              limitEntry(side, near(58_500), 0.03, { stopLoss: near(58_300) }),
            ],
            extraEntries: [
              { ...inFlight(0.03, near(57_600)), price: 60_000 },
              { ...inFlight(0.05, near(59_900)), price: 60_000 },
            ],
            farthestBrackets: record(side, near(57_600)),
          });
          expect(
            decideStopEdit(
              book,
              side,
              { orderId: 'S1', fromPrice: near(59_400), toPrice: near(58_600), reduceOnly: true },
              'refuse',
            ),
          ).toMatchObject({ kind: 'refuse' });
        });

        it('B3: the original mixed-scope stop-edit reproduction stays refused', () => {
          const book = enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.04, 60_000)],
            orders: [
              stopOrder(side, near(59_200), 0, { id: 'W0' }),
              stopOrder(side, near(58_400), 0),
              stopOrder(side, near(58_600), 0.04),
              limitEntry(side, near(58_600), 0.02, { stopLoss: near(58_200) }),
            ],
            extraEntries: [{ ...inFlight(0.04, near(59_700)), price: 60_000 }],
            farthestBrackets: record(side, near(58_200)),
          });
          expect(
            decideStopEdit(
              book,
              side,
              { orderId: 'W0', fromPrice: near(59_200), toPrice: near(57_500), reduceOnly: true },
              'refuse',
            ),
          ).toMatchObject({ kind: 'refuse' });
        });

        it('B3: an opening and a resting buy may scope their stops differently', () => {
          // long 0.03 @ 60,000, a whole stop at 58,700, a sized stop for 0.06 at 58,900 and a buy for 0.03 at 59,000
          // stopped at 57,900: a market buy of 0.04 stopped at 59,300 fit at a listed worst of 91.17. With the opening's
          // stop closing its own size and the resting buy's replacing the whole stop, the venue loses 133.13
          const book = enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 100 },
            positions: [openPosition(side, 0.03, 60_000)],
            orders: [
              stopOrder(side, near(58_700), 0, { id: 'whole' }),
              stopOrder(side, near(58_900), 0.06, { id: 'sized' }),
              limitEntry(side, near(59_000), 0.03, { id: 'buy', stopLoss: near(57_900) }),
            ],
            farthestBrackets: record(side, near(57_900)),
          });
          const stops = [
            { price: near(58_700), size: 'whole' as const, exit: exitAt(near(58_700)) },
            { price: near(58_900), size: 0.06, exit: exitAt(near(58_900)) },
          ];
          const world = (size: number) =>
            worstOf(
              [
                { size: 0.03, price: 60_000, id: 'held' },
                { size, price: fill, id: 'opening' },
              ],
              stops,
              [{ price: near(59_300), size }],
              [{ id: 'buy', price: near(59_000), size: 0.03, bracket: near(57_900) }],
            );
          expect(world(0.04)).toBeGreaterThan(130);
          const decision = decide(book, sendAt(0.04, near(59_300)));
          expect(decision.kind).not.toBe('fits');
          if (decision.kind === 'cap') expect(world(decision.availableSize)).toBeLessThanOrEqual(100 + 1e-6);
        });
      });
    }
  });
});

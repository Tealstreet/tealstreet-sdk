import type { Order, Position } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskWorkingEntry } from './enforcedRisk';

import { describe, expect, it } from 'vitest';
import { OrderSide, OrderStatus, OrderType, PositionMode, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  type EnforcedRiskBook,
  decideEntryStopAmend,
  decideStopEdit,
  enforceOpeningRisk,
  isWorkingOpeningOrder,
  readEnforcedRiskBudget,
  readEnforcedRiskVenueFloor,
  unknownBracketMessage,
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
  workedExamples,
} from './enforcedRisk.fixtures';
import {
  absorbFills,
  acknowledgeSend,
  applyVenueRead,
  clearReservation,
  EnforcedRiskReservationError,
  NO_RESERVATIONS,
  recordFill,
  releaseNotSent,
  reserveAmend,
  reserveRestingEntries,
  reserveSend,
  withReservations,
  type EnforcedRiskReservations,
  type NewReservation,
  type ReservationAck,
  type ReservationAmend,
  type ReservationVenueRead,
} from './enforcedRiskReservations';
import {
  LONG,
  SHORT,
  decide,
  editStop,
  seededRandom,
  walkVenue,
  ACCOUNT,
  SYMBOL,
  send,
  restingId,
  held,
} from './enforcedRisk.testHelpers';

describe('TEAL-479: confirmed replacements resolve unread entry stops', () => {
  const ACCOUNT = 'confirmed-entry-stop';

  const SYMBOL = 'BTCUSDT';

  const replacement = { scope: 'order' as const, replacesPrevious: true };

  const setup = (side: PositionSide, prior?: number | null) => {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
    const row = limitEntry(side, at(90), 1, { id: 'unknown' });
    const book: EnforcedRiskBook = {
      ...enforcedRiskBook({
        market: { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.01, price: 0.01 } },
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 100 },
        positions: [openPosition(side, 1, 100)],
        orders: [stopOrder(side, at(80)), row],
        farthestBrackets: {},
      }),
      entryStopReplacementOf: () => replacement,
    };
    const reserved = reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 0, hedged: false });
    const state =
      prior === undefined
        ? reserved
        : { ...reserved, sends: reserved.sends.map((held) => ({ ...held, bracketStop: prior })) };
    const pending = reserveAmend(state, {
      amendId: 'add-stop',
      venueOrderId: row.id,
      account: ACCOUNT,
      symbol: SYMBOL,
      side: entrySide,
      leg: 'net',
      price: at(90),
      marketFilled: false,
      nativeFilled: 0,
      nativeRemaining: 1,
      bracketStop: at(85),
    });
    const gated = (ledger: EnforcedRiskReservations, on = book) => withReservations(on, ledger, ACCOUNT, SYMBOL);
    const confirmation = { ...replacement, stop: at(85) };
    return { at, book, row, entrySide, state, pending, gated, confirmation };
  };

  it('the venue oracle cancels position stops, and every bracket only with `all`, when a separate close flattens', () => {
    for (const isLong of [true, false]) {
      const at = (price: number) => (isLong ? price : 200 - price);
      const world: Parameters<typeof walkVenue>[0] = {
        isLong,
        fee: 0,
        buffer: 0,
        referencePrice: 100,
        held: [{ id: 'held', price: 100, size: 1 }],
        stops: [],
        entries: [{ id: 'later', price: at(85), size: 1 }],
        mode: 'wholeStops',
        dropOnFlat: 'brackets',
        flattenAfter: 0,
      };
      expect(walkVenue({ ...world, brackets: [{ price: at(80), size: 1, scope: 'order' }] }).loss).toBe(5);
      // Bybit cancels a Partial bracket with the position too (TEAL-587)
      const partial = { ...world, dropOnFlat: 'all' as const, brackets: [{ price: at(80), size: 1, scope: 'order' as const }] };
      expect(walkVenue(partial).loss).toBe(Infinity);
      expect(walkVenue({ ...partial, stops: [{ price: at(80), exit: at(80), size: 'whole' }] }).loss).toBe(5);
      expect(walkVenue({ ...world, brackets: [{ price: at(80), size: 1, scope: 'position' }] }).loss).toBe(Infinity);
      expect(walkVenue({ ...world, stops: [{ price: at(80), exit: at(80), size: 'whole' }] }).loss).toBe(5);
      expect(
        walkVenue({ ...world, stops: [{ price: at(80), exit: at(80), size: 'whole', position: true }] }).loss,
      ).toBe(Infinity);
    }
  });

  it.each([1_400_001, 21_400_001])(
    'open: confirmed, timed-out and refused unread entry-stop amends count venue truth (seed %i)',
    { timeout: 600_000, meta: { testBudget: { runsEnv: 'ENTRY_STOP_RUNS', reason: 'Full unread entry-stop amendment sweep.' } } },
    (seed) => {
      // 10_000 runs took 103 s on master and 127 s on a loaded PR runner (seed 1400001, TEAL-724).
      // Keep routine CI below about 60 s; ENTRY_STOP_RUNS=40000 retains the full sweep.
      const RUNS = Number(process.env.ENTRY_STOP_RUNS ?? 4_000);
      const stats = {
        allowed: 0,
        refused: 0,
        accepted: 0,
        confirmed: 0,
        timeout: 0,
        rejected: 0,
        revoked: 0,
        opening: 0,
        heard: 0,
        heardConfirmed: 0,
        foldedFirst: 0,
        late: 0,
        lateConfirmed: 0,
      };
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(seed + run);
        const pick = (n: number) => Math.floor(random() * n);
        const isLong = random() < 0.5;
        const side = isLong ? LONG : SHORT;
        const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
        const at = (price: number) => (isLong ? price : 200 - price);
        const far = (a: number, b: number) => (isLong ? Math.min(a, b) : Math.max(a, b));
        const fee = 0.0005;
        const buffer = 0.0005;
        const exit = (price: number) => price * (isLong ? 1 - buffer : 1 + buffer);
        const heldSize = (1 + pick(15)) / 10;
        const positionStop = at(80 + pick(19));
        const maxLoss = 10 + pick(91);
        let record = random() < 0.5 ? undefined : at(65 + pick(20));
        const scope = (['order', 'position', 'unknown'] as const)[pick(3)];
        const replacement = { scope, replacesPrevious: random() < 0.8 };
        const entries = Array.from({ length: 1 + pick(2) }, (_, index) => {
          const price = at(90 + pick(9));
          const stop = at(
            Math.min(
              (isLong ? price : 200 - price) - 1,
              Math.max(record === undefined ? 60 : isLong ? record : 200 - record, 60) + pick(20),
            ),
          );
          return {
            id: `entry-${index}`,
            price,
            size: (1 + pick(10)) / 10,
            stop,
            reported: index > 0 && random() < 0.5,
            orderScoped: false,
          };
        });
        const row = entries[0];
        const toStop = at((isLong ? row.price : 200 - row.price) - 1 - pick(30));
        let unabsorbed = 0;
        let heardStop = row.stop;
        let heardOrderScoped = false;
        const book = (): EnforcedRiskBook => ({
          ...enforcedRiskBook({
            market: { ...LINEAR_BTCUSDT, takerFee: fee, precision: { price: 0.01, amount: 0.1 } },
            bufferBps: buffer * 10_000,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: maxLoss },
            positions: [openPosition(side, heldSize, 100)],
            orders: [
              stopOrder(side, positionStop, 0, { id: 'position' }),
              ...entries.map((entry) =>
                limitEntry(side, entry.price, entry.size, {
                  id: entry.id,
                  ...(entry === row ? { filled: unabsorbed, remaining: entry.size - unabsorbed } : {}),
                  ...(entry.reported ? { stopLoss: entry.stop } : {}),
                }),
              ),
            ],
            farthestBrackets: record === undefined ? {} : isLong ? { long: record } : { short: record },
          }),
          entryStopReplacementOf: () => replacement,
        });
        let state = reserveRestingEntries(NO_RESERVATIONS, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
        if (row.size > 0.1 && (isLong ? row.price > positionStop : row.price < positionStop) && random() < 0.3) {
          unabsorbed = Math.min(0.1, row.size / 2);
          state = recordFill(
            state,
            {
              account: ACCOUNT,
              symbol: SYMBOL,
              leg: 'net',
              side: entrySide,
              orderId: row.id,
              nativeSize: unabsorbed,
              price: row.price,
              heardAt: 1,
            },
            isLong ? heldSize : -heldSize,
          );
          stats.heard++;
        }
        const gated = (on = book()) => withReservations(on, state, ACCOUNT, SYMBOL);
        // walkVenue is pure, and most steps ask it about an unchanged world: walk each world once.
        const walked = new Map<string, number>();
        const walkOnce = (world: Parameters<typeof walkVenue>[0]) => {
          const key = JSON.stringify(world);
          let loss = walked.get(key);
          if (loss === undefined) walked.set(key, (loss = walkVenue(world).loss));
          return loss;
        };
        const truthWith = (dropOnFlat: 'brackets' | 'all', opening?: { price: number; size: number; stop: number }) =>
          walkOnce({
            isLong,
            fee,
            buffer,
            referencePrice: 100,
            partial: 0.1,
            mixed: true,
            mode: 'wholeStops',
            dropOnFlat,
            flattenAfter: 'any',
            cancellable: true,
            lossOnly: true,
            held: [
              { id: 'held', price: 100, size: heldSize },
              ...(unabsorbed > 0 ? [{ id: 'heard', price: row.price, size: unabsorbed }] : []),
              ...(opening ? [{ id: 'opening', price: opening.price, size: opening.size }] : []),
            ],
            closed: (opening ? fee * opening.price * opening.size : 0) + fee * unabsorbed * row.price,
            stops: [{ price: positionStop, exit: exit(positionStop), size: 'whole', position: true }],
            brackets: [
              ...(unabsorbed > 0
                ? [{ price: heardStop, size: unabsorbed, ...(heardOrderScoped ? { scope: 'order' as const } : {}) }]
                : []),
              ...(opening ? [{ price: opening.stop, size: opening.size }] : []),
            ],
            entries: entries.map((entry) => ({
              id: entry.id,
              price: entry.price,
              size: entry.size - (entry === row ? unabsorbed : 0),
              bracket: entry.stop,
              ...(entry.orderScoped ? { scope: 'order' as const } : {}),
            })),
          });
        // neither drop world bounds the other: a surviving per-order bracket can cause a later flat (review A of #4302)
        const truth = (opening?: { price: number; size: number; stop: number }) =>
          Math.max(...(['brackets', 'all'] as const).map((dropOnFlat) => truthWith(dropOnFlat, opening)));
        const fail = (message: string) =>
          new Error(
            `seed ${seed} run ${run}: ${message}: ${JSON.stringify({
              isLong,
              heldSize,
              positionStop,
              maxLoss,
              record,
              replacement,
              entries,
              toStop,
              state,
            })}`,
          );
        const checkCount = () => {
          const budget = readEnforcedRiskBudget(gated(), side);
          // An unbounded or unreadable count is never below the venue, so the oracle need not walk.
          if (!budget || !(budget.committedLoss < Infinity)) return;
          const actual = truth();
          if (budget.committedLoss < actual - 1e-5 * (1 + entries.length))
            throw fail(`count ${budget.committedLoss}, venue ${actual}`);
        };
        checkCount();
        const before = gated();
        state = reserveAmend(state, {
          amendId: 'replace',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: row.price,
          marketFilled: false,
          nativeFilled: unabsorbed,
          nativeRemaining: row.size - unabsorbed,
          bracketStop: toStop,
        });
        const after = book();
        if (random() < 0.5) {
          const folded = record === undefined ? toStop : far(record, toStop);
          after.farthestBrackets = isLong ? { long: folded } : { short: folded };
          stats.foldedFirst++;
        }
        const decision = decideEntryStopAmend(before, gated(after), side, { orderId: row.id, toStop });
        if (decision.kind !== 'allow') {
          state = releaseNotSent(state, 'replace');
          stats.refused++;
          continue;
        }
        stats.allowed++;
        if (record !== undefined) record = far(record, toStop);
        // Before an answer the earlier bracket remains venue truth and the ledger must still cover it.
        checkCount();
        const answer = pick(3);
        const confirmed = answer === 0 && scope === 'order' && replacement.replacesPrevious;
        if (answer === 0 || (answer === 1 && random() < 0.5)) {
          row.stop = toStop;
          row.orderScoped = scope === 'order';
          if (scope === 'order' && replacement.replacesPrevious) {
            heardStop = toStop;
            heardOrderScoped = true;
          }
        }
        // a price-unchanged follow-up amend answered first settles the stop amend before its own answer
        const late = answer !== 2 && random() < 0.4;
        if (late) {
          state = reserveAmend(state, {
            amendId: 'follow',
            venueOrderId: row.id,
            account: ACCOUNT,
            symbol: SYMBOL,
            side: entrySide,
            leg: 'net',
            price: row.price,
            marketFilled: false,
            nativeFilled: unabsorbed,
            nativeRemaining: row.size - unabsorbed,
          });
          state = acknowledgeSend(state, 'follow', { readAfter: 2, ...(random() < 0.5 ? { accepted: true } : {}) });
          checkCount();
          stats.late++;
        }
        if (answer === 2) {
          state = releaseNotSent(state, 'replace');
          stats.rejected++;
        } else {
          state = acknowledgeSend(state, 'replace', {
            readAfter: 2,
            ...(answer === 0 ? { accepted: true, confirmedBracket: { ...replacement, stop: toStop } } : {}),
          });
          if (answer === 0) stats.accepted++;
          else stats.timeout++;
          if (confirmed) {
            stats.confirmed++;
            if (unabsorbed > 0) stats.heardConfirmed++;
            if (late) {
              if (state.sends.find((entry) => entry.venueOrderIds.includes(row.id))?.confirmedBracket === undefined)
                throw fail('late accepted confirmation was dropped');
              stats.lateConfirmed++;
            }
          }
        }
        checkCount();
        const opening = {
          side: entrySide,
          legs: [{ price: 100, nativeSize: (1 + pick(5)) / 10, marketFilled: true }],
          attachedStop: at(99),
        };
        const outcome = enforceOpeningRisk(gated(), opening, 'cap');
        if (outcome.send) {
          const fillPrice = 100 * (isLong ? 1 + buffer : 1 - buffer);
          for (const size of [
            ...new Set([Math.min(0.1, outcome.nativeSize), outcome.nativeSize / 2, outcome.nativeSize]),
          ]) {
            const actual = truth({ price: fillPrice, size, stop: opening.attachedStop });
            if (actual > maxLoss + 1e-7) throw fail(`opening ${size} risks ${actual}`);
          }
          stats.opening++;
        }
        if (confirmed && random() < 0.5) {
          state = applyVenueRead(state, ACCOUNT, SYMBOL, {
            issuedAt: 2,
            orders: entries.map((entry) => ({
              id: entry.id,
              side: entrySide,
              status: OrderStatus.Open,
              ...(entry === row ? { stopLoss: undefined } : {}),
            })),
            positions: { net: isLong ? heldSize : -heldSize },
          });
          const held = state.sends.find((entry) => entry.venueOrderIds.includes(row.id));
          if (held?.confirmedBracket !== undefined || !held?.bracketUnread)
            throw fail('explicit no-stop read stayed confirmed');
          stats.revoked++;
        }
      }
      expect(stats.allowed).toBeGreaterThan(RUNS / 5);
      expect(stats.refused).toBeGreaterThan(RUNS / 20);
      for (const key of ['accepted', 'timeout', 'rejected'] as const)
        expect(stats[key], key).toBeGreaterThan(RUNS / 20);
      expect(stats.opening).toBeGreaterThan(RUNS / 100);
      expect(stats.confirmed).toBeGreaterThan(RUNS / 100);
      expect(stats.revoked).toBeGreaterThan(RUNS / 200);
      expect(stats.heard).toBeGreaterThan(RUNS / 10);
      expect(stats.heardConfirmed).toBeGreaterThan(RUNS / 1000);
      expect(stats.foldedFirst).toBeGreaterThan(RUNS / 3);
      expect(stats.late).toBeGreaterThan(RUNS / 20);
      expect(stats.lateConfirmed).toBeGreaterThan(RUNS / 500);
    },
  );

  for (const side of [LONG, SHORT]) {
    it(`${side}: only an accepted, confirmed order-scoped replacement unblocks the side`, () => {
      const { at, state, pending, gated, confirmation } = setup(side);
      expect(readEnforcedRiskBudget(gated(state), side)).toBeNull();
      expect(decideEntryStopAmend(gated(state), gated(pending), side, { orderId: 'unknown', toStop: at(85) })).toEqual({
        kind: 'allow',
      });
      const unconfirmed: ReservationAck[] = [
        { readAfter: 1 },
        { readAfter: 1, accepted: false, confirmedBracket: confirmation },
        { readAfter: 1, accepted: true },
        { readAfter: 1, accepted: true, confirmedBracket: { ...confirmation, scope: 'unknown' } },
        { readAfter: 1, accepted: true, confirmedBracket: { ...confirmation, scope: 'position' } },
        { readAfter: 1, accepted: true, confirmedBracket: { ...confirmation, replacesPrevious: false } },
        { readAfter: 1, accepted: true, confirmedBracket: { ...confirmation, stop: at(84) } },
      ];
      for (const ack of unconfirmed) {
        const held = acknowledgeSend(pending, 'add-stop', ack);
        expect(held.sends[0].bracketStop).toBeUndefined();
        expect(readEnforcedRiskBudget(gated(held), side)).toBeNull();
      }
      expect(readEnforcedRiskBudget(gated(releaseNotSent(pending, 'add-stop')), side)).toBeNull();
      const accepted = acknowledgeSend(pending, 'add-stop', {
        readAfter: 1,
        accepted: true,
        confirmedBracket: confirmation,
      });
      expect(accepted.sends[0].bracketStop).toBe(at(85));
      const budget = readEnforcedRiskBudget(gated(accepted), side);
      expect(budget?.committedLoss).toBeLessThanOrEqual(100);
      const market = side === LONG ? marketBuy(100, 0.01) : marketSell(100, 0.01);
      expect(enforceOpeningRisk(gated(accepted), market, 'cap').send).toBe(true);
    });

    it(`${side}: missing scope, position scope or surviving earlier stops retain the strict refusal`, () => {
      const { at, book, state, pending, gated } = setup(side);
      for (const capability of [
        undefined,
        { ...replacement, scope: 'position' as const },
        { ...replacement, scope: 'unknown' as const },
        { ...replacement, replacesPrevious: false },
      ]) {
        const on = { ...book, entryStopReplacementOf: () => capability };
        expect(
          decideEntryStopAmend(gated(state, on), gated(pending, on), side, { orderId: 'unknown', toStop: at(85) }),
        ).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
      }
    });

    it(`${side}: a fresh explicit no-stop read revokes confirmation; an unread field does not`, () => {
      const { row, entrySide, pending, gated, confirmation } = setup(side);
      const accepted = acknowledgeSend(pending, 'add-stop', {
        readAfter: 2,
        accepted: true,
        confirmedBracket: confirmation,
      });
      const venueRow = { id: row.id, status: OrderStatus.Open, side: entrySide };
      const read = (issuedAt: number, reportsNone: boolean) =>
        applyVenueRead(accepted, ACCOUNT, SYMBOL, {
          issuedAt,
          orders: [{ ...venueRow, ...(reportsNone ? { stopLoss: undefined } : {}) }],
          positions: { net: side === LONG ? 1 : -1 },
        });
      expect(readEnforcedRiskBudget(gated(read(1, true)), side)?.committedLoss).toBeLessThanOrEqual(100);
      expect(readEnforcedRiskBudget(gated(read(2, false)), side)?.committedLoss).toBeLessThanOrEqual(100);
      const contradicted = read(2, true);
      expect(contradicted.sends[0].bracketUnread).toBe(true);
      expect(contradicted.sends[0].confirmedBracket).toBeUndefined();
      expect(readEnforcedRiskBudget(gated(contradicted), side)).toBeNull();
    });

    it(`${side}: explicit absence revokes without positions and before an unrelated ack's later cutoff`, () => {
      const { row, entrySide, pending, gated, confirmation } = setup(side);
      const accepted = acknowledgeSend(pending, 'add-stop', {
        readAfter: 2,
        accepted: true,
        confirmedBracket: confirmation,
      });
      const later = acknowledgeSend(accepted, accepted.sends[0].sendId, { readAfter: 10 });
      expect(later.sends[0].readAfter).toBe(10);
      const absent = { id: row.id, status: OrderStatus.Open, side: entrySide, stopLoss: undefined };
      for (const positions of [{}, { net: null }]) {
        const read = (issuedAt: number) =>
          applyVenueRead(later, ACCOUNT, SYMBOL, { issuedAt, orders: [absent], positions });
        expect(read(1).sends[0].confirmedBracket).toBeDefined();
        const contradicted = read(2);
        expect(contradicted.sends[0].confirmedBracket).toBeUndefined();
        expect(contradicted.sends[0].bracketUnread).toBe(true);
        expect(readEnforcedRiskBudget(gated(contradicted), side)).toBeNull();
      }
    });

    it(`${side}: confirmation also resolves a riding entry while retaining older known brackets`, () => {
      for (const prior of [null, side === LONG ? 70 : 130]) {
        const { at, pending, gated, confirmation } = setup(side, prior);
        const accepted = acknowledgeSend(pending, 'add-stop', {
          readAfter: 1,
          accepted: true,
          confirmedBracket: confirmation,
        });
        expect(accepted.sends[0].bracketStop).toBe(prior === null ? at(85) : prior);
        expect(accepted.sends[0].knownBrackets).toContain(at(85));
        if (prior !== null) expect(accepted.sends[0].knownBrackets).toContain(prior);
        expect(readEnforcedRiskBudget(gated(accepted), side)?.committedLoss).toBeLessThanOrEqual(100);
      }
    });

    it(`${side}: recovery is bounded by L and the farthest recorded bracket`, () => {
      const { at, book, state, pending, gated } = setup(side);
      const recorded = {
        ...book,
        orders: [...book.orders, limitEntry(side, at(95), 1, { id: 'second' })],
        farthestBrackets: side === LONG ? { long: at(86) } : { short: at(86) },
      };
      expect(
        decideEntryStopAmend(gated(state, recorded), gated(pending, recorded), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
      const foldedFirst = { ...recorded, farthestBrackets: side === LONG ? { long: at(85) } : { short: at(85) } };
      expect(
        decideEntryStopAmend(gated(state, recorded), gated(pending, foldedFirst), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
      const smallLimit = {
        ...book,
        policy: { ...book.policy, kind: 'enforced' as const, maxLoss: { kind: 'amount' as const, value: 1 } },
      };
      expect(
        decideEntryStopAmend(gated(state, smallLimit), gated(pending, smallLimit), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
      const two = {
        ...book,
        orders: [...book.orders, limitEntry(side, at(95), 1, { id: 'second' })],
        farthestBrackets: side === LONG ? { long: at(70) } : { short: at(70) },
      };
      expect(
        decideEntryStopAmend(gated(state, two), gated(pending, two), side, { orderId: 'unknown', toStop: at(85) }),
      ).toEqual({ kind: 'allow' });
      const noRecord = { ...two, farthestBrackets: {} };
      const newlyFolded = { ...noRecord, farthestBrackets: foldedFirst.farthestBrackets };
      expect(
        decideEntryStopAmend(gated(state, noRecord), gated(pending, newlyFolded), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
      const widerRecord = { ...two, farthestBrackets: side === LONG ? { long: at(40) } : { short: at(40) } };
      expect(
        decideEntryStopAmend(gated(state, two), gated(pending, widerRecord), side, {
          orderId: 'unknown',
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse' });
    });

    it(`${side}: an omitted runtime record is handled as unread in admission and advice`, () => {
      const { at, book, state, pending, gated } = setup(side);
      const on = { ...book, farthestBrackets: undefined } as unknown as EnforcedRiskBook;
      expect(
        decideEntryStopAmend(gated(state, on), gated(pending, on), side, { orderId: 'unknown', toStop: at(85) }),
      ).toEqual({ kind: 'allow' });
      const market = side === LONG ? marketBuy(100, 0.01) : marketSell(100, 0.01);
      expect(enforceOpeningRisk(gated(state, on), market, 'cap').send).toBe(false);
    });

    it(`${side}: replacement resolves only its owned unabsorbed fills, preserving price and size`, () => {
      const { at, book, state, row, entrySide, gated, confirmation } = setup(side);
      const event = {
        account: ACCOUNT,
        symbol: SYMBOL,
        leg: 'net' as const,
        side: entrySide,
        orderId: row.id,
        nativeSize: 0.25,
        price: at(90),
        heardAt: 1,
      };
      const filled = recordFill(state, event, side === LONG ? 1 : -1);
      const on = {
        ...book,
        orders: book.orders.map((order) => (order.id === row.id ? { ...order, filled: 0.25, remaining: 0.75 } : order)),
      };
      const amend = (ledger: EnforcedRiskReservations) =>
        reserveAmend(ledger, {
          amendId: 'fill-stop',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: at(90),
          nativeFilled: 0.25,
          nativeRemaining: 0.75,
          marketFilled: false,
          bracketStop: at(85),
        });
      const before = gated(filled, on);
      const owned = before.extraEntries?.find((entry) => entry.filled);
      expect(owned).toMatchObject({ nativeSize: 0.25, price: at(90), filled: true });
      if (!owned) throw new Error('expected an unabsorbed fill');
      expect(before.reservationOf?.(owned)?.orderId).toBe(row.id);
      const pendingFill = amend(filled);
      expect(decideEntryStopAmend(before, gated(pendingFill, on), side, { orderId: row.id, toStop: at(85) })).toEqual({
        kind: 'allow',
      });
      const accepted = acknowledgeSend(pendingFill, 'fill-stop', {
        readAfter: 2,
        accepted: true,
        confirmedBracket: confirmation,
      });
      const counted = gated(accepted, on);
      expect(counted.extraEntries?.find((entry) => entry.filled)).toMatchObject({
        nativeSize: 0.25,
        price: at(90),
        filled: true,
        stop: at(85),
      });
      expect(readEnforcedRiskBudget(counted, side)?.committedLoss).toBeLessThanOrEqual(100);
      const unrelated = recordFill(
        filled,
        { ...event, orderId: 'elsewhere', nativeSize: 0.1, price: at(88), heardAt: 2 },
        side === LONG ? 1 : -1,
      );
      expect(
        decideEntryStopAmend(gated(unrelated, on), gated(amend(unrelated), on), side, {
          orderId: row.id,
          toStop: at(85),
        }),
      ).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
    });

    it(`${side}: confirmation leaves an already known bracket on its existing path`, () => {
      const { at, pending, confirmation } = setup(side, side === LONG ? 70 : 130);
      const accepted = acknowledgeSend(pending, 'add-stop', {
        readAfter: 1,
        accepted: true,
        confirmedBracket: confirmation,
      });
      expect(accepted.sends[0].bracketStop).toBe(at(70));
      expect(accepted.sends[0].confirmedBracket).toBeUndefined();
    });

    it(`${side}: advice offers only a replacement that the same gate admits`, () => {
      const { book, state, gated } = setup(side);
      const market = side === LONG ? marketBuy(100, 0.01) : marketSell(100, 0.01);
      const refused = enforceOpeningRisk(gated(state), market, 'cap');
      expect(refused.send).toBe(false);
      if (refused.send || refused.decision.kind !== 'refuse') throw new Error('expected the unread entry refusal');
      const entry = refused.decision.unknownBracketEntries?.[0];
      expect(entry?.addStopAt).toBeDefined();
      if (entry?.addStopAt === undefined) throw new Error('expected an admitted replacement price');
      expect(refused.message).toContain(`Add a stop loss at ${entry?.addStopAt}, or cancel it.`);
      expect(
        decideEntryStopAmend(gated(state), gated(state), side, { orderId: entry?.orderId, toStop: entry.addStopAt }),
      ).toEqual({ kind: 'allow' });
      for (const capability of [
        undefined,
        { ...replacement, scope: 'position' as const },
        { ...replacement, replacesPrevious: false },
      ]) {
        const on = { ...book, entryStopReplacementOf: () => capability };
        const outcome = enforceOpeningRisk(gated(state, on), market, 'cap');
        expect(outcome.send).toBe(false);
        if (outcome.send) throw new Error('expected the unread entry refusal');
        expect(outcome.message).not.toContain('Add a stop loss');
      }
    });

    describe(`${side}: a confirmation answered after a newer amend settled it`, () => {
      const lateSetup = (moveStop?: number) => {
        const base = setup(side);
        const { at, row, entrySide, pending } = base;
        const moved = reserveAmend(pending, {
          amendId: 'move',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: at(89),
          marketFilled: false,
          nativeFilled: 0,
          nativeRemaining: 1,
          ...(moveStop === undefined ? {} : { bracketStop: moveStop }),
        });
        return { ...base, moved };
      };
      const market = side === LONG ? marketBuy(100, 0.01) : marketSell(100, 0.01);

      it('resolves the bracket whether the newer answer was accepted or timed out', () => {
        for (const newer of [{ readAfter: 1, accepted: true }, { readAfter: 1 }]) {
          const { at, moved, gated, confirmation } = lateSetup();
          const settled = acknowledgeSend(moved, 'move', newer);
          expect(settled.sends[0].bracketStop).toBeUndefined();
          expect(readEnforcedRiskBudget(gated(settled), side)).toBeNull();
          const late = acknowledgeSend(settled, 'add-stop', {
            readAfter: 2,
            accepted: true,
            confirmedBracket: confirmation,
          });
          expect(late.sends[0].bracketStop).toBe(at(85));
          expect(late.sends[0].confirmedBracket).toEqual({ stop: at(85), readAfter: 2 });
          expect(readEnforcedRiskBudget(gated(late), side)?.committedLoss).toBeLessThanOrEqual(100);
          expect(enforceOpeningRisk(gated(late), market, 'cap').send).toBe(true);
        }
      });

      it('keeps the bracket unknown without exact, accepted, order-scoped replacement evidence', () => {
        const { at, moved, gated, confirmation } = lateSetup();
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        const unconfirmed: ReservationAck[] = [
          { readAfter: 2 },
          { readAfter: 2, accepted: false, confirmedBracket: confirmation },
          { readAfter: 2, accepted: true },
          { readAfter: 2, accepted: true, confirmedBracket: { ...confirmation, scope: 'position' } },
          { readAfter: 2, accepted: true, confirmedBracket: { ...confirmation, scope: 'unknown' } },
          { readAfter: 2, accepted: true, confirmedBracket: { ...confirmation, replacesPrevious: false } },
          { readAfter: 2, accepted: true, confirmedBracket: { ...confirmation, stop: at(84) } },
        ];
        for (const ack of unconfirmed) {
          const held = acknowledgeSend(settled, 'add-stop', ack);
          expect(held.sends[0].bracketStop).toBeUndefined();
          expect(held.sends[0].confirmedBracket).toBeUndefined();
          expect(readEnforcedRiskBudget(gated(held), side)).toBeNull();
          // its answer is final: a second, accepting copy proves nothing more
          const again = acknowledgeSend(held, 'add-stop', {
            readAfter: 3,
            accepted: true,
            confirmedBracket: confirmation,
          });
          expect(again.sends[0].bracketStop).toBeUndefined();
        }
      });

      it('keeps the bracket unknown once a newer amend may have moved the stop', () => {
        const { at, row, entrySide, moved, gated, confirmation } = lateSetup(side === LONG ? 84 : 116);
        const late = (ledger: EnforcedRiskReservations) =>
          acknowledgeSend(ledger, 'add-stop', { readAfter: 3, accepted: true, confirmedBracket: confirmation });
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        expect(readEnforcedRiskBudget(gated(late(settled)), side)).toBeNull();
        const priceOnly = lateSetup();
        const answered = acknowledgeSend(priceOnly.moved, 'move', { readAfter: 1, accepted: true });
        const restopped = reserveAmend(answered, {
          amendId: 'restop',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: at(89),
          marketFilled: false,
          nativeFilled: 0,
          nativeRemaining: 1,
          bracketStop: at(83),
        });
        const restoppedLate = late(restopped);
        expect(restoppedLate.sends[0].confirmedBracket).toBeUndefined();
        expect(
          readEnforcedRiskBudget(gated(acknowledgeSend(restoppedLate, 'restop', { readAfter: 4 })), side),
        ).toBeNull();
      });

      it('keeps the bracket unknown after a read explicitly shows no stop', () => {
        const { row, entrySide, moved, gated, confirmation } = lateSetup();
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        const read = applyVenueRead(settled, ACCOUNT, SYMBOL, {
          issuedAt: 1,
          orders: [{ id: row.id, status: OrderStatus.Open, side: entrySide, stopLoss: undefined }],
          positions: { net: side === LONG ? 1 : -1 },
        });
        const late = acknowledgeSend(read, 'add-stop', {
          readAfter: 2,
          accepted: true,
          confirmedBracket: confirmation,
        });
        expect(late.sends[0].confirmedBracket).toBeUndefined();
        expect(readEnforcedRiskBudget(gated(late), side)).toBeNull();
      });

      it('a refusal reported for it stops a later accepting answer', () => {
        const { moved, gated, confirmation } = lateSetup();
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        const refused = releaseNotSent(settled, 'add-stop');
        expect(refused.sends[0].lateConfirmable).toBeUndefined();
        const late = acknowledgeSend(refused, 'add-stop', {
          readAfter: 2,
          accepted: true,
          confirmedBracket: confirmation,
        });
        expect(readEnforcedRiskBudget(gated(late), side)).toBeNull();
      });

      it('keeps the id of a late answer taken', () => {
        const { at, row, entrySide, moved } = lateSetup();
        const settled = acknowledgeSend(moved, 'move', { readAfter: 1, accepted: true });
        expect(() =>
          reserveAmend(settled, {
            amendId: 'add-stop',
            venueOrderId: row.id,
            account: ACCOUNT,
            symbol: SYMBOL,
            side: entrySide,
            leg: 'net',
            price: at(89),
            marketFilled: false,
            nativeFilled: 0,
            nativeRemaining: 1,
          }),
        ).toThrow(EnforcedRiskReservationError);
      });

      it('a stop removal pending before the settling answer counts as when answered on time', () => {
        const { at, row, entrySide, moved, gated, confirmation } = lateSetup();
        const removing = reserveAmend(moved, {
          amendId: 'remove',
          venueOrderId: row.id,
          account: ACCOUNT,
          symbol: SYMBOL,
          side: entrySide,
          leg: 'net',
          price: at(89),
          marketFilled: false,
          nativeFilled: 0,
          nativeRemaining: 1,
          bracketStop: null,
        });
        const confirm = { readAfter: 2, accepted: true, confirmedBracket: confirmation };
        const late = acknowledgeSend(
          acknowledgeSend(removing, 'move', { readAfter: 1, accepted: true }),
          'add-stop',
          confirm,
        );
        const onTime = acknowledgeSend(acknowledgeSend(removing, 'add-stop', confirm), 'move', {
          readAfter: 1,
          accepted: true,
        });
        const decision = (ledger: EnforcedRiskReservations) => ({
          bracketStop: ledger.sends[0].bracketStop,
          knownBrackets: ledger.sends[0].knownBrackets,
          pending: ledger.sends[0].pendingAmends?.map((a) => a.bracketStop),
          budget: readEnforcedRiskBudget(gated(ledger), side)?.committedLoss ?? null,
          send: enforceOpeningRisk(gated(ledger), market, 'cap').send,
        });
        expect(late.sends[0].bracketStop).toBe(at(85));
        expect(decision(late)).toEqual(decision(onTime));
        const removed = (ledger: EnforcedRiskReservations) =>
          acknowledgeSend(ledger, 'remove', { readAfter: 3, accepted: true });
        expect(removed(late).sends[0].bracketStop).toBeNull();
        expect(decision(removed(late))).toEqual(decision(removed(onTime)));
      });

      it('a timed-out amend answered late stays unknown', () => {
        const { pending, gated, confirmation } = setup(side);
        const timedOut = acknowledgeSend(pending, 'add-stop', { readAfter: 1 });
        const late = acknowledgeSend(timedOut, 'add-stop', {
          readAfter: 2,
          accepted: true,
          confirmedBracket: confirmation,
        });
        expect(late.sends[0].bracketStop).toBeUndefined();
        expect(readEnforcedRiskBudget(gated(late), side)).toBeNull();
      });
    });
  }
});

describe('reservations: every admitted opening send (§4.4)', () => {
  const sell = (sendId: string, nativeSize: number, extra: Partial<NewReservation> = {}) =>
    send(sendId, nativeSize, { side: OrderSide.Sell, ...extra });

  const reserveAll = (...sends: NewReservation[]) => sends.reduce(reserveSend, NO_RESERVATIONS);

  const counted = (state: EnforcedRiskReservations, book = enforcedRiskBook(), side?: OrderSide) =>
    (withReservations(book, state, ACCOUNT, SYMBOL).extraEntries ?? [])
      .filter((entry) => side === undefined || entry.side === side)
      .reduce((total, entry) => total + entry.nativeSize, 0);

  const fill = (orderId: string, nativeSize: number, heardAt = 0, price = 60_000, side = OrderSide.Buy) => ({
    account: ACCOUNT,
    symbol: SYMBOL,
    leg: 'net' as const,
    side,
    nativeSize,
    price,
    // a venue id or a minted client id: the event carries whichever the test names
    orderId,
    clientOrderId: orderId,
    heardAt,
  });

  const read = (issuedAt: number, net: number, orders: ReservationVenueRead['orders'] = []) => ({
    issuedAt,
    orders,
    positions: { net },
  });

  const amendOf = (
    amendId: string,
    price: number,
    nativeRemaining: number,
    extra: Partial<ReservationAmend> = {},
  ): ReservationAmend => ({
    amendId,
    venueOrderId: 'v1',
    account: ACCOUNT,
    symbol: SYMBOL,
    side: OrderSide.Buy,
    leg: 'net',
    price,
    marketFilled: false,
    nativeFilled: 0,
    nativeRemaining,
    ...extra,
  });

  it('a second send reads the first one admitted, before anything shows', () => {
    const state = reserveAll(send('c1', 0.04, { bracketStop: 59_000 }));
    const book = withReservations(workedExamples.linearFirstEntry(), state, ACCOUNT, SYMBOL);
    expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'cap', availableSize: 0.049 });
    expect(() => reserveSend(state, send('c1', 0.01))).toThrow('already reserved');
  });

  it('its own live row deduplicates: the row and the reservation count once, never both', () => {
    const state = reserveAll(send('c1', 0.04, { marketFilled: false, price: 59_500 }));
    const row = (remaining: number, status = OrderStatus.Open) =>
      limitEntry(LONG, 59_500, 0.04, { id: 'v1', clientOrderId: 'c1', remaining, status });
    expect(counted(state, enforcedRiskBook({ orders: [row(0.04)] }))).toBe(0);
    // this app's Creating placeholder is counted by the walk, so it deduplicates too
    expect(counted(state, enforcedRiskBook({ orders: [row(0.04, OrderStatus.Creating)] }))).toBe(0);
    // the row shrank by a fill the position may not hold yet: the reservation counts that part again
    expect(counted(state, enforcedRiskBook({ orders: [row(0.01)] }))).toBeCloseTo(0.03, 12);
    // the row left (filled, cancelled, or a ghost retired): nothing is released by it
    expect(counted(state, enforcedRiskBook({ orders: [row(0.04, OrderStatus.Closed)] }))).toBe(0.04);
    expect(counted(state)).toBe(0.04);
    // another order's row, or a reduce-only one, deduplicates nothing
    expect(counted(state, enforcedRiskBook({ orders: [{ ...row(0.04), clientOrderId: 'other' }] }))).toBe(0.04);
    expect(counted(state, enforcedRiskBook({ orders: [{ ...row(0.04), reduceOnly: true }] }))).toBe(0.04);
  });

  it('a chase or TWAP row deduplicates by its algo id', () => {
    const state = reserveAll(send('algo-1', 0.04));
    const book = enforcedRiskBook({
      extraEntries: [{ id: 'algo-1', side: OrderSide.Buy, price: 60_000, nativeSize: 0.025, marketFilled: true }],
    });
    // the book's own 0.025 plus the 0.015 the running chase no longer shows
    expect(counted(state, book)).toBeCloseTo(0.04, 12);
  });

  it('rule 1: a throw before the send or a definitive refusal releases it', () => {
    const state = reserveAll(send('c1', 0.04), send('c2', 0.02));
    expect(held(releaseNotSent(state, 'c1'))).toEqual(['c2']);
    expect(releaseNotSent(state, 'nope')).toBe(state);
    // its own heard fill proves it reached the venue: rule 1 cannot release it
    const filled = recordFill(state, fill('c1', 0.01, 1), 0);
    expect(releaseNotSent(filled, 'c1')).toBe(filled);
  });

  it('rule 3: its own fills release it once the position holds them, at their fill price until then', () => {
    let state = reserveAll(send('c1', 0.04));
    state = recordFill(state, fill('c1', 0.03, 1, 60_010), 0.089);
    const entries = withReservations(enforcedRiskBook(), state, ACCOUNT, SYMBOL).extraEntries;
    expect(entries).toEqual([
      { side: OrderSide.Buy, price: 60_010, nativeSize: 0.03, marketFilled: true, filled: true },
      { side: OrderSide.Buy, price: 60_000, nativeSize: expect.closeTo(0.01, 12), marketFilled: true },
    ]);
    // the position moved more than the 0.01 still unfilled could explain: the heard 0.03 has landed
    const partly = absorbFills(state, ACCOUNT, SYMBOL, { net: 0.119 });
    expect(partly.sends[0].absorbedNative).toBeCloseTo(0.03, 12);
    expect(counted(partly)).toBeCloseTo(0.01, 12);
    // a move the unheard rest alone could explain absorbs nothing
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 0.099 })).toBe(state);
    state = recordFill(state, fill('c1', 0.01, 2), 0.089);
    expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 0.089 }))).toEqual(['c1']);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 0.129 })).toEqual(NO_RESERVATIONS);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: null })).toBe(state);
  });

  it('NX review: a fill another send may have made unheard never releases the wrong send', () => {
    // c1 and c2 overlap; c2 fills, the position shows it, but its fill event has not arrived. c1's fill is
    // heard. Position growth "matches" c1, yet c1's fill is not in the position: releasing c1 would leave
    // its fill counted nowhere.
    let state = reserveAll(send('c1', 1), send('c2', 1, { price: 59_000, marketFilled: false }));
    state = recordFill(state, fill('c1', 1, 1), 0);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 1 })).toBe(state);
    expect(counted(state)).toBe(2);
    // once c2's fill is heard too, both are explained and the position holding both releases both
    state = recordFill(state, fill('c2', 1, 2, 59_000), 1);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 1 })).toBe(state);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 2 })).toEqual(NO_RESERVATIONS);
  });

  it('rule 3: a move larger than every unheard fill could make proves the heard fill landed', () => {
    // c2 rests for 0.5 and may have filled unheard; c1's heard 1 is the only way the position moved by 1
    let state = reserveAll(send('c1', 1), send('c2', 0.5, { price: 59_000, marketFilled: false }));
    state = recordFill(state, fill('c1', 1, 1), 0);
    expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 1 }))).toEqual(['c2']);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 0.5 })).toBe(state);
  });

  it('rule 3: an equal fill of either send is never credited to one of them by guess', () => {
    let state = reserveAll(send('c1', 1), send('c2', 1));
    state = recordFill(state, fill('c1', 1, 1), 0);
    state = recordFill(state, fill('c2', 1, 2), 0);
    // one of the two landed, and either could be it
    const after = absorbFills(state, ACCOUNT, SYMBOL, { net: 1 });
    expect(after).toBe(state);
    expect(counted(after)).toBe(2);
  });

  it('rule 3: a reduce-only fill on the trade is journaled, so a net move is never misread', () => {
    let state = reserveAll(send('c1', 1));
    state = recordFill(state, fill('c1', 1, 1), 5);
    state = recordFill(state, fill('tp', 1, 2, 60_000, OrderSide.Sell), 5);
    // net 5: neither landed, or both did
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 5 })).toBe(state);
    // net 6: c1's fill landed and the close did not, so its journal stays until a frame holds the close
    const landed = absorbFills(state, ACCOUNT, SYMBOL, { net: 6 });
    expect(landed.sends).toEqual([]);
    expect(landed.journals).toEqual([
      {
        account: ACCOUNT,
        symbol: SYMBOL,
        leg: 'net',
        baseline: 6,
        baselineAt: 1,
        fills: [expect.objectContaining({ signedNative: -1 })],
      },
    ]);
    expect(absorbFills(landed, ACCOUNT, SYMBOL, { net: 5 })).toEqual(NO_RESERVATIONS);
    // an unreadable fill size stops absorption until a venue read resyncs the journal
    const blind = recordFill(reserveAll(send('c1', 1)), fill('c1', NaN, 1), 5);
    expect(absorbFills(blind, ACCOUNT, SYMBOL, { net: 6 })).toBe(blind);
  });

  it('rule 4: never on a timer; a venue read issued after readAfter that shows it gone releases it', () => {
    const sent = reserveAll(send('c1', 0.04));
    // in flight: no read can release it
    expect(applyVenueRead(sent, ACCOUNT, SYMBOL, read(1_000_000, 0))).toEqual(sent);
    const acked = acknowledgeSend(sent, 'c1', { venueOrderIds: ['v1'], readAfter: 100 });
    expect(acked.sends[0]).toMatchObject({ clientIds: ['c1'], venueOrderIds: ['v1'], readAfter: 100 });
    // a read issued before readAfter proves nothing, however late it lands
    expect(applyVenueRead(acked, ACCOUNT, SYMBOL, read(99, 0))).toEqual(acked);
    // a fresh read showing it open holds it, by either id
    const open = { id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy };
    expect(held(applyVenueRead(acked, ACCOUNT, SYMBOL, read(100, 0, [open])))).toEqual(['c1']);
    expect(
      held(applyVenueRead(acked, ACCOUNT, SYMBOL, read(100, 0, [{ ...open, id: 'x', clientOrderId: 'c1' }]))),
    ).toEqual(['c1']);
    // absent, or terminal: released
    expect(applyVenueRead(acked, ACCOUNT, SYMBOL, read(100, 0))).toEqual(NO_RESERVATIONS);
    expect(applyVenueRead(acked, ACCOUNT, SYMBOL, read(100, 0.04, [{ ...open, status: OrderStatus.Closed }]))).toEqual(
      NO_RESERVATIONS,
    );
  });

  it('rule 4: a send with no venue id needs no opening order open on its side at all', () => {
    const order = (side: OrderSide, extra: Partial<ReservationVenueRead['orders'][number]> = {}) => ({
      id: 'z',
      status: OrderStatus.Open,
      side,
      ...extra,
    });
    // no id at all, a timeout that holds only its minted client id, or a host's local intent id
    for (const clientIds of [[], ['c1'], ['intent-7']]) {
      const state = acknowledgeSend(reserveAll(send('c1', 0.04, { clientIds })), 'c1', { readAfter: 10 });
      expect(state.sends[0].venueOrderIds).toEqual([]);
      // an opening order on its side may be it, whether or not the read echoes a client id
      expect(held(applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, [order(OrderSide.Buy)])))).toEqual(['c1']);
      expect(
        held(applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, [order(OrderSide.Buy, { clientOrderId: 'x' })]))),
      ).toEqual(['c1']);
      expect(
        applyVenueRead(
          state,
          ACCOUNT,
          SYMBOL,
          read(10, 0, [order(OrderSide.Sell), order(OrderSide.Buy, { reduceOnly: true })]),
        ),
      ).toEqual(NO_RESERVATIONS);
    }
  });

  it("rule 4: a read without the send's leg in its positions releases nothing", () => {
    let state = acknowledgeSend(reserveAll(send('c1', 1)), 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
    state = recordFill(state, fill('c1', 0.5, 2), 0);
    for (const positions of [{}, { net: null }, { long: 1, short: 0 }]) {
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, { issuedAt: 5, orders: [], positions })).toEqual(state);
    }
  });

  it('rule 4: fills heard before the read are in its positions, so the read absorbs them', () => {
    let state = acknowledgeSend(reserveAll(send('c1', 1, { marketFilled: false })), 'c1', { readAfter: 10 });
    state = recordFill(state, fill('c1', 0.25, 5), 3);
    state = recordFill(state, fill('c1', 0.25, 20), 3);
    const open = { id: 'c1', status: OrderStatus.Open, side: OrderSide.Buy };
    const resynced = applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 3.25, [open]));
    expect(resynced.sends[0].absorbedNative).toBe(0.25);
    expect(resynced.journals[0]).toMatchObject({ baseline: 3.25, fills: [{ heardAt: 20 }] });
  });

  it('rule 5: Clear releases it; a cleared send that may have filled unheard stops absorption until a read', () => {
    let state = reserveAll(send('c1', 1), send('c2', 1));
    state = recordFill(state, fill('c2', 1, 1), 0);
    const cleared = clearReservation(state, 'c1', 3);
    expect(held(cleared)).toEqual(['c2']);
    // c1 might have filled and landed unheard: the position's move cannot be read as c2's
    expect(absorbFills(cleared, ACCOUNT, SYMBOL, { net: 1 })).toBe(cleared);
    const acked = acknowledgeSend(cleared, 'c2', { readAfter: 5 });
    const open = { id: 'c2', status: OrderStatus.Open, side: OrderSide.Buy };
    const resynced = applyVenueRead(acked, ACCOUNT, SYMBOL, read(5, 2, [open]));
    expect(resynced).toEqual(NO_RESERVATIONS);
    expect(clearReservation(state, 'nope', 3)).toBe(state);
  });

  it('an amend holds the new worst case beside a row that does not show it yet', () => {
    const resting = limitEntry(LONG, 59_500, 0.02, { id: 'v1', clientOrderId: 'c1' });
    const book = enforcedRiskBook({ orders: [resting], plannedStops: { long: 59_000 } });
    const amend = amendOf('a1', 59_800, 0.05);
    // an order no reservation holds: the amend refuses until the host reserves its resting row
    expect(() => reserveAmend(NO_RESERVATIONS, amend)).toThrow(EnforcedRiskReservationError);
    expect(() => reserveAmend(NO_RESERVATIONS, amend)).toThrow('no reservation holds');
    const restingHeld = reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 1, hedged: false });
    const fresh = reserveAmend(restingHeld, amend);
    expect(held(fresh)).toEqual([restingId('v1')]);
    // the row may still rest at its old terms: it counts at those, and the amend's worst case beside it, the terms the
    // venue floor's world (the row's) does not hold (TEAL-504)
    const before = withReservations(book, fresh, ACCOUNT, SYMBOL);
    expect(before.orders).toBe(book.orders);
    expect(before.extraEntries).toEqual([
      { side: OrderSide.Buy, price: 59_800, nativeSize: 0.05, marketFilled: false, alternateTerms: true },
    ]);
    // a row at the new terms covers only the amend while it is pending: the venue may still hold the old ones
    const shown = enforcedRiskBook({ orders: [{ ...resting, price: 59_800, remaining: 0.05 }] });
    expect(withReservations(shown, fresh, ACCOUNT, SYMBOL).extraEntries).toEqual([
      { side: OrderSide.Buy, price: 59_500, nativeSize: 0.02, marketFilled: false, alternateTerms: true },
    ]);
    // once accepted, the row and the reservation count once
    const accepted = acknowledgeSend(fresh, 'a1', { readAfter: 2, accepted: true });
    expect(withReservations(shown, accepted, ACCOUNT, SYMBOL).extraEntries).toEqual([]);
    // refused: the order still rests at its old terms, which stay reserved
    expect(releaseNotSent(fresh, 'a1')).toEqual(restingHeld);
    // its fills heard meanwhile count at their price, and the rest of the old terms beside them
    const filledMeanwhile = releaseNotSent(recordFill(fresh, fill('v1', 0.01, 1, 59_500), 0), 'a1');
    expect(held(filledMeanwhile)).toEqual([restingId('v1')]);
    expect(withReservations(enforcedRiskBook(), filledMeanwhile, ACCOUNT, SYMBOL).extraEntries).toEqual([
      { side: OrderSide.Buy, price: 59_500, nativeSize: 0.01, marketFilled: true, filled: true },
      { side: OrderSide.Buy, price: 59_500, nativeSize: 0.01, marketFilled: false },
    ]);
    expect(() => reserveAmend(fresh, amend)).toThrow('already reserved');

    // an order its send still holds: the amend raises that reservation, and a refusal reverts it
    let held1 = reserveAll(send('c1', 0.02, { price: 59_500, marketFilled: false }));
    held1 = acknowledgeSend(held1, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
    held1 = recordFill(held1, fill('v1', 0.005, 2, 59_500), 0);
    const raised = reserveAmend(held1, amend);
    expect(held(raised)).toEqual(['c1']);
    expect(raised.sends[0]).toMatchObject({ nativeSize: 0.055, price: 59_800, amended: true });
    expect(releaseNotSent(raised, 'a1')).toEqual(held1);
    // answered: no read can release it until one issued after the amend's own readAfter
    const answered = acknowledgeSend(raised, 'a1', { readAfter: 50 });
    expect(answered.sends[0]).not.toHaveProperty('pendingAmends');
    expect(answered.sends[0]).toMatchObject({ nativeSize: 0.055, price: 59_800, amended: true, readAfter: 50 });
    expect(held(applyVenueRead(answered, ACCOUNT, SYMBOL, read(49, 0.005)))).toEqual(['c1']);
  });

  it('a conditional send keeps its trigger, so the walk activates it there like a live one', () => {
    const state = reserveAll(send('c1', 0.2, { price: 58_000, trigger: 58_000 }));
    expect(withReservations(enforcedRiskBook(), state, ACCOUNT, SYMBOL).extraEntries).toEqual([
      { side: OrderSide.Buy, price: 58_000, nativeSize: 0.2, marketFilled: true, trigger: 58_000 },
    ]);
    const book = withReservations(
      enforcedRiskBook({ plannedStops: { long: 59_000 }, orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' })] }),
      state,
      ACCOUNT,
      SYMBOL,
    );
    expect(decide(book, marketBuy(60_000, 0.01))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
  });

  describe('review round 7: the journal baseline never misses a heard fill', () => {
    it('Claude A seed 14820: a close heard before a refusal stays journaled for the next send', () => {
      // one-way, long 2: c0 sells, a reduce-only close is heard, c0 is refused, c1 sells and fills
      let state = reserveAll(sell('c0', 4));
      state = recordFill(state, fill('ro1', 1, 1, 60_000, OrderSide.Sell), 2);
      state = releaseNotSent(state, 'c0');
      state = reserveSend(state, sell('c1', 2));
      state = recordFill(state, fill('ro2', 1, 2, 60_000, OrderSide.Sell), 2);
      state = recordFill(state, fill('c1', 2, 3, 60_000, OrderSide.Sell), 2);
      // the store lands both closes: net 0, which c1's fill alone would explain too
      const landed = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
      expect(held(landed)).toEqual(['c1']);
      // c1's heard 2, and both closes, which the store may not hold yet either
      expect(counted(landed, enforcedRiskBook(), OrderSide.Sell)).toBe(4);
      expect(absorbFills(landed, ACCOUNT, SYMBOL, { net: -2 })).toEqual(NO_RESERVATIONS);
    });

    it('Claude B: a stop fill heard with nothing held is in the next send’s journal', () => {
      const stopped = recordFill(NO_RESERVATIONS, fill('stop', 1, 1, 59_000, OrderSide.Sell), 3);
      // the trader flips inside the position frame's lag
      let state = reserveSend(stopped, sell('c0', 1));
      state = recordFill(state, fill('c0', 1, 2, 60_000, OrderSide.Sell), 3);
      expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 2 }))).toEqual(['c0']);
      // with nothing held the close lands and its journal goes
      expect(absorbFills(stopped, ACCOUNT, SYMBOL, { net: 2 })).toEqual(NO_RESERVATIONS);
    });

    it('Claude A P2: a reduce-only buy closing a short with nothing held never releases a later buy', () => {
      let state = recordFill(NO_RESERVATIONS, fill('ro', 1, 1), -1);
      state = reserveSend(state, send('c1', 1));
      state = recordFill(state, fill('c1', 1, 2), -1);
      expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 0 }))).toEqual(['c1']);
    });

    it('Claude A P1: clearing the last send while the store lags its unheard fill blinds its leg', () => {
      let state = clearReservation(reserveAll(send('c1', 1)), 'c1', 5);
      // what it may have filled unheard keeps counting until a read issued after the Clear holds it
      expect(state).toEqual({
        sends: [],
        journals: [
          {
            account: ACCOUNT,
            symbol: SYMBOL,
            leg: 'net',
            baseline: null,
            baselineAt: 5,
            fills: [{ clearedSide: OrderSide.Buy, signedNative: 1, price: 60_000, heardAt: 5 }],
          },
        ],
      });
      expect(counted(state)).toBe(1);
      state = reserveSend(state, send('c2', 1));
      state = recordFill(state, fill('c2', 1, 6), 0);
      // the store lands c1's fill: it cannot be read as c2's
      expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 1 })).toBe(state);
      // a read issued after the Clear resyncs it
      state = acknowledgeSend(state, 'c2', { venueOrderIds: ['v2'], readAfter: 7 });
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(7, 2))).toEqual(NO_RESERVATIONS);
    });

    it('Claude A P3 and B N2: a Clear keeps its heard fills journaled and counted until the store holds them', () => {
      let state = reserveAll(send('c1', 1));
      state = recordFill(state, fill('c1', 1, 1, 60_010), 0);
      state = recordFill(state, fill('ro', 1, 2, 60_000, OrderSide.Sell), 0);
      // the venue shows c1 finished; the store holds neither fill yet
      state = clearReservation(state, 'c1', 3);
      expect(state.sends).toEqual([]);
      // the close no reservation holds counts on the side it moves until the store holds it too
      expect(withReservations(enforcedRiskBook(), state, ACCOUNT, SYMBOL).extraEntries).toEqual([
        { side: OrderSide.Buy, price: 60_010, nativeSize: 1, marketFilled: true, filled: true },
        { side: OrderSide.Sell, price: 60_000, nativeSize: 1, marketFilled: true, filled: true },
      ]);
      // a sell opens next: the store landing only the close cannot read as its fill
      state = reserveSend(state, sell('c2', 1));
      state = recordFill(state, fill('c2', 1, 4, 60_000, OrderSide.Sell), 0);
      expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: -1 }))).toEqual(['c2']);
      state = acknowledgeSend(state, 'c2', { venueOrderIds: ['v2'], readAfter: 5 });
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(5, -1))).toEqual(NO_RESERVATIONS);
    });
  });

  describe('review round 7: a read that cannot resync a leg blinds it', () => {
    it('Claude A P9 (seed 8811): a stale read releasing a send that filled unheard', () => {
      let state = reserveAll(send('c1', 2), send('c2', 3));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 5 });
      // c1 filled 2 unheard; c2's fill of 2 is heard at 12 with the store at 0
      state = recordFill(state, fill('c2', 2, 12), 0);
      // a read issued at 10 lands: c1 is gone, and its positions hold c1's 2
      state = applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 2));
      expect(held(state)).toEqual(['c2']);
      expect(state.journals[0]).toMatchObject({ baseline: null, baselineAt: 12 });
      // the store then shows c1's 2 and c2's unheard 1: c2's heard 2 has not landed
      expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 3 })).toBe(state);
    });

    it('Claude B: a read issued before a heard fill releases its send and leaves the journal blind', () => {
      let state = reserveAll(send('c0', 2), send('c1', 1));
      state = acknowledgeSend(state, 'c0', { venueOrderIds: ['v0'], readAfter: 10 });
      state = recordFill(state, fill('c0', 1, 20), 0);
      state = applyVenueRead(state, ACCOUNT, SYMBOL, read(15, 2));
      expect(held(state)).toEqual(['c1']);
      state = recordFill(state, fill('c1', 1, 21), 2);
      expect(held(absorbFills(state, ACCOUNT, SYMBOL, { net: 2 }))).toEqual(['c1']);
    });
  });

  describe('review round 7: each amend is held on its own', () => {
    const resting = (sendId: string, nativeSize: number) => {
      const state = reserveAll(send(sendId, nativeSize, { price: 59_500, marketFilled: false }));
      return acknowledgeSend(state, sendId, { venueOrderIds: ['v1'], readAfter: 1 });
    };

    it('Claude B B3: an amend covers fills its row shows that nothing has heard', () => {
      // the venue filled 0.003: the row shows it, the event is unheard and the position still 0
      const state = reserveAmend(resting('c1', 0.004), amendOf('a1', 59_600, 0.004, { nativeFilled: 0.003 }));
      expect(state.sends[0].nativeSize).toBeCloseTo(0.007, 12);
      const row = limitEntry(LONG, 59_600, 0.007, { id: 'v1', clientOrderId: 'c1', remaining: 0.004, filled: 0.003 });
      // pending, a row at the new terms covers only the amend: the old terms' 0.004 still counts beside it
      expect(counted(state, enforcedRiskBook({ orders: [row] }))).toBeCloseTo(0.007, 12);
      const accepted = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      expect(counted(accepted, enforcedRiskBook({ orders: [row] }))).toBeCloseTo(0.003, 12);
      // a row still at the old terms counts them, with the old terms' unshown 0.003 and the amend's 0.007
      const stale = { ...row, price: 59_500, remaining: 0.001 };
      expect(counted(state, enforcedRiskBook({ orders: [stale] }))).toBeCloseTo(0.01, 12);
    });

    for (const side of [LONG, SHORT]) {
      it(`${side}: a close by stop names an order with an unanswered amend once, and not while its cancel is in flight`, () => {
        const isLong = side === LONG;
        const m = (x: number) => (isLong ? x : 120_000 - x);
        const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
        const placed = reserveAll(send('c1', 0.004, { side: entrySide, price: m(59_500), marketFilled: false }));
        const acked = acknowledgeSend(placed, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
        // the amend's terms differ from the row's: the venue holds one of them, and the reservation reads both
        const state = reserveAmend(acked, amendOf('a1', m(59_600), 0.004, { side: entrySide }));
        const row = limitEntry(side, m(59_500), 0.004, { id: 'v1', clientOrderId: 'c1' });
        const bookWith = (entry: Order) =>
          withReservations(
            enforcedRiskBook({
              maxLoss: { kind: 'amount', value: 100 },
              positions: [openPosition(side, 0.02, 60_000)],
              orders: [stopOrder(side, m(59_000), 0, { id: 'sl' }), entry],
            }),
            state,
            ACCOUNT,
            SYMBOL,
          );
        // the amend's layer is an entry of its own in the book, with no id
        expect(bookWith(row).extraEntries).toEqual([
          expect.objectContaining({ side: entrySide, price: m(59_600), nativeSize: 0.004 }),
        ]);
        expect(bookWith(row).extraEntries?.[0]).not.toHaveProperty('id');
        const past = {
          orderId: 'sl',
          fromPrice: m(59_000),
          toPrice: m(60_100),
          fromNativeSize: 'whole' as const,
          toNativeSize: 'whole' as const,
          reduceOnly: true,
        };
        expect(decideStopEdit(bookWith(row), side, past, 'refuse')).toMatchObject({
          kind: 'allow',
          warning: { entries: [{ orderId: 'v1', side: entrySide, price: m(59_500), nativeSize: 0.004 }] },
        });
        expect(decideStopEdit(bookWith({ ...row, status: OrderStatus.Canceling }), side, past, 'refuse')).toEqual({
          kind: 'allow',
        });
      });
    }

    it('Claude A P4 and P4b: refusing the second drag never releases the placed send or its heard fill', () => {
      let state = recordFill(resting('c1', 0.04), fill('v1', 0.03, 2, 59_500), 0);
      state = reserveAmend(state, amendOf('a1', 59_600, 0.03));
      state = reserveAmend(state, amendOf('a2', 59_700, 0.03));
      state = acknowledgeSend(state, 'a1', { readAfter: 3 });
      state = releaseNotSent(state, 'a2');
      expect(held(state)).toEqual(['c1']);
      expect(state.sends[0]).toMatchObject({ price: 59_600, nativeSize: expect.closeTo(0.06, 12), amended: true });
      expect(state.sends[0]).not.toHaveProperty('pendingAmends');
      expect(state.journals[0].fills).toEqual([{ sendId: 'c1', orderId: 'v1', signedNative: 0.03, price: 59_500, heardAt: 2 }]);
      // the send's own late ack after an amend leaves the amend held
      const late = acknowledgeSend(reserveAmend(resting('c2', 0.02), amendOf('a3', 59_600, 0.03)), 'c2', {
        readAfter: 9,
      });
      expect(late.sends[0].pendingAmends).toHaveLength(1);
      expect(held(releaseNotSent(late, 'a3'))).toEqual(['c2']);
    });

    it('Claude A P4d: a refused first amend and an accepted second count the second', () => {
      let state = reserveAmend(resting('c1', 0.02), amendOf('a1', 59_800, 0.05));
      state = reserveAmend(state, amendOf('a2', 59_900, 0.06));
      state = releaseNotSent(state, 'a1');
      expect(state.sends[0]).toMatchObject({ price: 59_900, nativeSize: 0.06 });
      state = acknowledgeSend(state, 'a2', { readAfter: 4 });
      expect(state.sends[0]).toMatchObject({ price: 59_900, nativeSize: 0.06, amended: true });
      const row = limitEntry(LONG, 59_900, 0.06, { id: 'v1', clientOrderId: 'c1' });
      expect(counted(state, enforcedRiskBook({ orders: [row] }))).toBe(0);
      // an older amend's late answer changes nothing
      expect(acknowledgeSend(state, 'a1', { readAfter: 9 })).toBe(state);
      expect(releaseNotSent(state, 'a1')).toBe(state);
    });

    it('overlapping amends hold the largest size until answered, and a timeout keeps it', () => {
      let state = reserveAmend(resting('c1', 0.02), amendOf('a1', 59_600, 0.06));
      state = reserveAmend(state, amendOf('a2', 59_700, 0.03));
      expect(state.sends[0]).toMatchObject({ price: 59_700, nativeSize: 0.06 });
      // a2's answer settles a1 too; either may have timed out unapplied, so 0.06 stays
      state = acknowledgeSend(state, 'a2', { readAfter: 5 });
      expect(state.sends[0]).toMatchObject({ price: 59_700, nativeSize: 0.06, amended: true });
      expect(state.sends[0]).not.toHaveProperty('pendingAmends');
      // accepted, the venue holds a2's terms alone
      const accepted = reserveAmend(resting('c1', 0.02), amendOf('a1', 59_600, 0.06));
      const both = acknowledgeSend(reserveAmend(accepted, amendOf('a2', 59_700, 0.03)), 'a2', {
        readAfter: 5,
        accepted: true,
      });
      expect(both.sends[0]).toMatchObject({ price: 59_700, nativeSize: 0.03, amended: true });
    });

    it('Claude A B4: an amend sent before the ack binds the venue id finds its send by client id', () => {
      // c1 is unacked; the venue filled 0.03 unheard, and its row (v1, c1) shows the amend's 0.05 left
      const unacked = reserveAll(send('c1', 0.04, { price: 59_500, marketFilled: false }));
      const state = reserveAmend(unacked, amendOf('a1', 59_800, 0.05, { clientOrderId: 'c1', nativeFilled: 0.03 }));
      expect(held(state)).toEqual(['c1']);
      expect(state.sends[0]).toMatchObject({
        clientIds: ['c1'],
        venueOrderIds: ['v1'],
        nativeSize: expect.closeTo(0.08, 12),
      });
      const row = limitEntry(LONG, 59_800, 0.08, { id: 'v1', clientOrderId: 'c1', remaining: 0.05, filled: 0.03 });
      // pending, the send's own 0.04 still counts beside the row at the amend's terms
      expect(counted(state, enforcedRiskBook({ orders: [row] }))).toBeCloseTo(0.07, 12);
      const accepted = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      expect(counted(accepted, enforcedRiskBook({ orders: [row] }))).toBeCloseTo(0.03, 12);
      // a row without its client id cannot find its send: it reserves on its own, and the row deduplicates only one
      const bare = limitEntry(LONG, 59_500, 0.04, { id: 'v1', remaining: 0.01, filled: 0.03 });
      const lost = amendOf('a1', 59_800, 0.05, { nativeFilled: 0.03 });
      expect(() => reserveAmend(unacked, lost)).toThrow('reserve its resting row first');
      const split = reserveAmend(
        reserveRestingEntries(unacked, enforcedRiskBook({ orders: [bare] }), ACCOUNT, SYMBOL, { at: 1, hedged: false }),
        lost,
      );
      expect(held(split)).toEqual(['c1', restingId('v1')]);
      const shownBare = { ...bare, price: 59_800, remaining: 0.05, amount: 0.08 };
      expect(counted(split, enforcedRiskBook({ orders: [shownBare] }))).toBeGreaterThanOrEqual(0.04 + 0.03 - 1e-12);
    });
  });

  describe('review round 8', () => {
    const STOP = stopOrder(LONG, 59_000, 0, { id: 'stop' });
    const lossOf = (state: EnforcedRiskReservations, orders: Order[] = [], net = 0) =>
      readEnforcedRiskBudget(
        withReservations(
          enforcedRiskBook({
            orders: [STOP, ...orders],
            positions: net > 0 ? [openPosition(LONG, net, 60_000)] : [],
            farthestBrackets: { long: 59_000 },
          }),
          state,
          ACCOUNT,
          SYMBOL,
        ),
        LONG,
      )?.committedLoss ?? NaN;
    // what the venue holds: 0.03 filled at 59,900 and 0.01 resting at 59,100
    const trueLoss = readEnforcedRiskBudget(
      enforcedRiskBook({
        orders: [STOP, limitEntry(LONG, 59_100, 0.01)],
        positions: [openPosition(LONG, 0.03, 59_900)],
        farthestBrackets: { long: 59_000 },
      }),
      LONG,
    )?.committedLoss as number;

    it('Claude A PA: lots filled unheard before a drag toward the stop keep their old price', () => {
      expect(trueLoss).toBeCloseTo(30.65, 1);
      let state = reserveAll(send('c1', 0.04, { price: 59_900, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      // the venue filled 0.03: the row shows it, the event is unheard and the position still flat
      state = reserveAmend(state, amendOf('a1', 59_100, 0.01, { nativeFilled: 0.03 }));
      const newRow = limitEntry(LONG, 59_100, 0.04, { id: 'v1', remaining: 0.01, filled: 0.03 });
      const oldRow = limitEntry(LONG, 59_900, 0.04, { id: 'v1', remaining: 0.01, filled: 0.03 });
      // pending, with the row at the new terms, the old ones or none
      for (const rows of [[newRow], [oldRow], []]) expect(lossOf(state, rows)).toBeGreaterThanOrEqual(trueLoss - 1e-9);
      // accepted (the bug committed 7.54) or timed out
      for (const accepted of [true, false]) {
        const settled = acknowledgeSend(state, 'a1', { readAfter: 2, accepted });
        expect(settled.sends[0].priorFill).toEqual({ price: 59_900, marketFilled: false });
        for (const rows of [[newRow], []]) expect(lossOf(settled, rows)).toBeGreaterThanOrEqual(trueLoss - 1e-9);
      }
      // heard, those fills count at their own price; the row still prices at the old terms, since a stale one
      // may hold more lots filled under them, until a read issued after the answer shows the position
      const accepted = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      const heard = recordFill(accepted, fill('v1', 0.03, 3, 59_900), 0);
      expect(lossOf(heard, [newRow])).toBeGreaterThanOrEqual(trueLoss - 1e-9);
      expect(lossOf(applyVenueRead(heard, ACCOUNT, SYMBOL, read(1, 0)), [newRow])).toBeGreaterThan(trueLoss + 3);
      // the read holds the fills: the drag frees what it should
      const shown = applyVenueRead(
        heard,
        ACCOUNT,
        SYMBOL,
        read(3, 0.03, [{ id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy }]),
      );
      expect(shown.sends[0]).not.toHaveProperty('priorFill');
      // the store's 0.03 sits at the fixture's 60,000 entry, 3 more than the true 59,900
      expect(lossOf(shown, [newRow], 0.03)).toBeLessThan(lossOf(heard, [newRow]) - 5);
      expect(lossOf(shown, [newRow], 0.03)).toBeGreaterThanOrEqual(trueLoss - 1e-9);
    });

    it('Claude A PB: a refused amend of an order reserved at its own gate keeps its old terms', () => {
      const v9 = limitEntry(LONG, 59_500, 0.02, { id: 'v9' });
      let state = reserveRestingEntries(NO_RESERVATIONS, enforcedRiskBook({ orders: [v9] }), ACCOUNT, SYMBOL, {
        at: 1,
        hedged: false,
      });
      state = reserveAmend(state, amendOf('a1', 59_600, 0.02, { venueOrderId: 'v9' }));
      state = reserveSend(state, send('c2', 0.02));
      state = acknowledgeSend(state, 'c2', { venueOrderIds: ['v2'], readAfter: 2 });
      // v9 fills unheard; the amend is refused ("already filled")
      state = releaseNotSent(state, 'a1');
      expect(held(state)).toEqual([restingId('v9'), 'c2']);
      // c2's fill is heard with the store flat, then a frame lands v9's 0.02 only
      state = recordFill(state, fill('v2', 0.02, 3), 0);
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0.02 });
      expect(held(state)).toEqual([restingId('v9'), 'c2']);
      // the venue holds 0.04: the store's 0.02 and what is reserved cover it
      expect(0.02 + counted(state)).toBeGreaterThanOrEqual(0.04 - 1e-12);
    });

    it('Claude A: a shrinking amend whose order fills at its old size first still counts the old size', () => {
      const v9 = limitEntry(LONG, 59_500, 0.004, { id: 'v9' });
      const start = reserveRestingEntries(NO_RESERVATIONS, enforcedRiskBook({ orders: [v9] }), ACCOUNT, SYMBOL, {
        at: 1,
        hedged: false,
      });
      const amended = reserveAmend(start, amendOf('a1', 59_500, 0.001, { venueOrderId: 'v9' }));
      // the order fills all 0.004 at its old terms, unheard, and its row leaves
      for (const settle of [
        (s: EnforcedRiskReservations) => releaseNotSent(s, 'a1'),
        (s: EnforcedRiskReservations) => acknowledgeSend(s, 'a1', { readAfter: 2 }),
      ]) {
        expect(counted(amended)).toBeGreaterThanOrEqual(0.004);
        expect(counted(settle(amended))).toBeCloseTo(0.004, 12);
      }
    });

    it('Claude B N1: a resting row ahead of the position counts what it shows filled until a read confirms it', () => {
      const row = limitEntry(LONG, 59_500, 0.01, { id: 'v7', remaining: 0.006, filled: 0.004 });
      const book = enforcedRiskBook({ orders: [row] });
      let state = reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 1, hedged: false });
      // the store is flat: the venue holds 0.004 and may fill 0.006 more
      expect(counted(state, book)).toBeCloseTo(0.004, 12);
      expect(counted(state)).toBeCloseTo(0.01, 12);
      // the earlier fill is heard late and is credited to it: still 0.01 with the row gone
      state = recordFill(state, fill('v7', 0.004, 2, 59_500), 0);
      expect(counted(state)).toBeCloseTo(0.01, 12);
      // the store lands it, but the remaining's unheard fills could explain that move too: it stays a heard lot
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0.004 });
      expect(0.004 + counted(state)).toBeGreaterThanOrEqual(0.01 - 1e-12);
      // a read issued after it was reserved holds those fills: the remaining 0.006 still counts
      const open = { id: 'v7', status: OrderStatus.Open, side: OrderSide.Buy };
      state = applyVenueRead(state, ACCOUNT, SYMBOL, read(3, 0.004, [open]));
      expect(state.sends[0]).not.toHaveProperty('filledUnconfirmed');
      expect(counted(state)).toBeCloseTo(0.006, 12);
      expect(counted(state, enforcedRiskBook({ orders: [row] }))).toBe(0);
    });

    it('Claude B N2: a Clear counts its own unheard fill until a read issued after it resyncs the leg', () => {
      let state = reserveAll(send('c1', 0.02, { price: 59_900, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      state = recordFill(state, fill('v1', 0.005, 2, 59_900), 0);
      state = clearReservation(state, 'c1', 3);
      expect(state.sends).toEqual([]);
      expect(counted(state)).toBeCloseTo(0.02, 12);
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(2, 0.02))).toEqual(state);
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(3, 0.02))).toEqual(NO_RESERVATIONS);
    });
  });

  describe('NX design review', () => {
    const thrown = (run: () => unknown) => {
      try {
        run();
      } catch (error) {
        return error;
      }
      return undefined;
    };

    it('a fill heard while idle, then a send, then a frame holding only the idle fill: the send is not absorbed', () => {
      let state = recordFill(NO_RESERVATIONS, fill('other-device', 1, 1), 0);
      state = reserveSend(state, send('c1', 1));
      state = recordFill(state, fill('c1', 1, 2), 0);
      const framed = absorbFills(state, ACCOUNT, SYMBOL, { net: 1 });
      expect(held(framed)).toEqual(['c1']);
      // either fill may be the one the frame holds, so both still count
      expect(counted(framed)).toBe(2);
    });

    it('only venue ids prove an order absent: a local intent id never does', () => {
      // the host keeps its own order-intent id beside the client order id; the venue returns neither as `id`
      const state = acknowledgeSend(reserveAll(send('c1', 0.04, { clientIds: ['intent-7', 'c1'] })), 'c1', {
        readAfter: 10,
      });
      const live = { id: 'v9', status: OrderStatus.Open, side: OrderSide.Buy };
      expect(held(applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, [live])))).toEqual(['c1']);
      // its venue id bound, a read without that id or its client id proves it gone, whatever else is open
      const bound = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 10 });
      expect(applyVenueRead(bound, ACCOUNT, SYMBOL, read(10, 0, [live]))).toEqual(NO_RESERVATIONS);
      expect(held(applyVenueRead(bound, ACCOUNT, SYMBOL, read(10, 0, [{ ...live, clientOrderId: 'c1' }])))).toEqual([
        'c1',
      ]);
      // a client id is never read as a venue id
      expect(held(applyVenueRead(bound, ACCOUNT, SYMBOL, read(10, 0, [{ ...live, id: 'c1' }])))).toEqual([]);
    });

    it('a resting entry nobody reserved is reserved at the first gate, and only its own evidence releases it', () => {
      const other = limitEntry(LONG, 59_500, 0.05, { id: 'v7', clientOrderId: 'web-3', remaining: 0.03, filled: 0.02 });
      const mine = limitEntry(LONG, 59_400, 0.01, { id: 'v8', clientOrderId: 'c1' });
      const ghost = limitEntry(LONG, 59_300, 0.01, { id: 'ghost-c2', status: OrderStatus.Creating });
      const close = limitEntry(SHORT, 60_500, 0.02, { id: 'v9', reduceOnly: true });
      const ask = limitEntry(SHORT, 60_600, 0.02, { id: 'v10' });
      const book = enforcedRiskBook({ orders: [other, mine, ghost, close, ask] });
      const mineHeld = reserveAll(send('c1', 0.01, { price: 59_400, marketFilled: false }));
      const state = reserveRestingEntries(mineHeld, book, ACCOUNT, SYMBOL, { at: 5, hedged: false });
      expect(held(state)).toEqual(['c1', restingId('v7'), restingId('v10')]);
      expect(state.sends[1]).toEqual({
        sendId: restingId('v7'),
        venueOrderIds: ['v7'],
        clientIds: ['web-3'],
        account: ACCOUNT,
        symbol: SYMBOL,
        side: OrderSide.Buy,
        leg: 'net',
        price: 59_500,
        nativeSize: 0.03,
        marketFilled: false,
        readAfter: 5,
        absorbedNative: 0,
        filledBeforeReserved: expect.closeTo(0.02, 12),
        filledUnconfirmed: true,
        restsUnfilled: true,
      });
      expect(state.sends[2]).toMatchObject({ side: OrderSide.Sell, leg: 'net', nativeSize: 0.02 });
      expect(state.sends[2]).not.toHaveProperty('filledUnconfirmed');
      expect(reserveRestingEntries(state, book, ACCOUNT, SYMBOL, { at: 6, hedged: false })).toBe(state);
      // its row deduplicates its remaining; what the row shows filled counts until a read confirms the position
      // holds it, and once the row leaves before the position moves, all of it still counts
      expect(counted(state, book)).toBeCloseTo(0.02, 12);
      expect(counted(state, enforcedRiskBook({ orders: [mine] }), OrderSide.Buy)).toBeCloseTo(0.05, 12);
      const live = [other, mine, ask].map(({ id, clientOrderId, side }) => ({
        id,
        clientOrderId,
        side,
        status: OrderStatus.Open,
      }));
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(4, 0, live))).toEqual(state);
      const confirmed = applyVenueRead(state, ACCOUNT, SYMBOL, read(5, 0.02, live));
      expect(held(confirmed)).toEqual(held(state));
      expect(confirmed.sends[1]).not.toHaveProperty('filledUnconfirmed');
      expect(counted(confirmed, book)).toBe(0);
      expect(counted(confirmed, enforcedRiskBook({ orders: [mine] }), OrderSide.Buy)).toBeCloseTo(0.03, 12);
      // its fills by venue id release it once the position holds them, and once the earlier fills are confirmed
      const fillV7 = (from: EnforcedRiskReservations) =>
        absorbFills(recordFill(from, fill('v7', 0.03, 7, 59_500), 0.02), ACCOUNT, SYMBOL, { net: 0.05 });
      expect(held(fillV7(confirmed))).toEqual(['c1', restingId('v10')]);
      expect(held(fillV7(state))).toEqual(held(state));
      // a read issued once it was reserved, without its venue id, releases it; an older one cannot
      const open = { id: 'v8', clientOrderId: 'c1', status: OrderStatus.Open, side: OrderSide.Buy };
      expect(held(applyVenueRead(state, ACCOUNT, SYMBOL, read(4, 0, [open])))).toEqual(held(state));
      expect(held(applyVenueRead(state, ACCOUNT, SYMBOL, read(5, 0, [open])))).toEqual(['c1']);
      expect(held(clearReservation(state, restingId('v7'), 6))).toEqual(['c1', restingId('v10')]);
      // an amend of it counts only what it filled since it was reserved, as the row shows
      const amended = reserveAmend(state, amendOf('a1', 59_600, 0.03, { venueOrderId: 'v7', nativeFilled: 0.03 }));
      expect(amended.sends[1].nativeSize).toBeCloseTo(0.04, 12);
      // in hedge mode a resting sell reserves on the short leg
      const hedged = reserveRestingEntries(NO_RESERVATIONS, enforcedRiskBook({ orders: [ask] }), ACCOUNT, SYMBOL, {
        at: 1,
        hedged: true,
      });
      expect(hedged.sends[0].leg).toBe('short');
    });

    it('hedge mode: a send that closes its leg cannot reserve, reduce-only or not', () => {
      for (const closer of [sell('c1', 1, { leg: 'long' }), send('c2', 1, { leg: 'short' })]) {
        const error = thrown(() => reserveSend(NO_RESERVATIONS, closer));
        expect(error).toBeInstanceOf(EnforcedRiskReservationError);
        expect(error).toMatchObject({ code: 'hedgeCloser' });
      }
      expect(
        thrown(() => reserveAmend(NO_RESERVATIONS, amendOf('a1', 60_100, 1, { side: OrderSide.Sell, leg: 'long' }))),
      ).toMatchObject({ code: 'hedgeCloser' });
      expect(thrown(() => reserveAll(send('c1', 1), send('c1', 1)))).toMatchObject({ code: 'alreadyReserved' });
      // openings on their own legs, and one-way sends of either side, reserve
      const state = reserveAll(send('c3', 1, { leg: 'long' }), sell('c4', 1, { leg: 'short' }), sell('c5', 1));
      expect(held(state)).toEqual(['c3', 'c4', 'c5']);
    });
  });

  describe('review round 10', () => {
    const longStop = () => stopOrder(LONG, 59_000, 0, { id: 'stop-long' });
    const gate = (
      state: EnforcedRiskReservations,
      book: EnforcedRiskBook,
      candidate: Parameters<typeof enforceOpeningRisk>[1],
      mode: 'cap' | 'refuse',
    ) => enforceOpeningRisk(withReservations(book, state, ACCOUNT, SYMBOL), candidate, mode);
    /** A long entry's loss at its own bracket, linear, fee 0.05% and buffer 5 bps as in the fixtures. */
    const lossAtBracket = (price: number, size: number, bracket: number) => {
      const exit = bracket * (1 - 0.0005);
      return size * (price - exit) + 0.0005 * size * (price + exit);
    };

    it('NX doc review F1: a double-tapped plain sell never opens an unstopped short', () => {
      const book = enforcedRiskBook({ positions: [openPosition(LONG, 1, 60_000)], orders: [longStop()] });
      const tap = marketSell(60_000, 1);
      let state = NO_RESERVATIONS;
      // credited in full, it goes reduce-only: whatever closes the long first, it cannot open
      expect(gate(state, book, tap, 'cap')).toMatchObject({
        send: true,
        nativeSize: 1,
        capped: false,
        sends: [{ nativeSize: 1, reduceOnly: true, reserve: 'close' }],
        decision: { kind: 'allow', why: 'reducing' },
      });
      state = reserveSend(state, sell('c1', 1, { closeOnly: true }));
      // the first sell may close the whole long first: the second would open a short with no stop
      for (const mode of ['cap', 'refuse'] as const) {
        expect(gate(state, book, tap, mode)).toMatchObject({
          send: false,
          decision: { kind: 'refuse', reason: 'noStop', reducingSize: 0 },
        });
      }
      // with a planned stop for the short, the second is an opening priced as if from flat: capped to what fits
      const planned = { ...book, plannedStops: { short: 61_000 } };
      expect(gate(state, planned, tap, 'cap')).toMatchObject({
        send: true,
        nativeSize: 0.089,
        sends: [{ nativeSize: 0.089, reduceOnly: false, reserve: 'send', bracketStop: 61_000 }],
        decision: { kind: 'cap', reducingSize: 0 },
      });
      // its fill heard before the store holds it still takes the credit
      state = recordFill(state, fill('c1', 1, 1, 60_000, OrderSide.Sell), 1);
      expect(gate(state, book, tap, 'cap').send).toBe(false);
      // once the store holds it the trade is flat, and a sell is an opening like any other
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
      expect(state).toEqual(NO_RESERVATIONS);
      expect(gate(state, enforcedRiskBook({ orders: [longStop()] }), tap, 'cap')).toMatchObject({
        send: false,
        decision: { reason: 'noStop' },
      });
    });

    it('a reduce-only close in flight takes the closing credit a plain order would get, and opens nothing', () => {
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 1, 60_000)],
        orders: [longStop()],
        plannedStops: { short: 61_000 },
      });
      const close = marketSell(60_000, 1, { reduceOnly: true });
      expect(gate(NO_RESERVATIONS, book, close, 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 1, reduceOnly: true, reserve: 'close' }],
      });
      // a resting take profit or a stop executes only once price reaches it: not a pending close
      expect(
        gate(NO_RESERVATIONS, book, { ...close, legs: [{ price: 60_500, nativeSize: 1, marketFilled: false }] }, 'cap'),
      ).toMatchObject({ send: true, sends: [{ nativeSize: 1, reduceOnly: true }] });
      expect(
        gate(NO_RESERVATIONS, book, { ...close, legs: [{ price: 60_500, nativeSize: 1, marketFilled: false }] }, 'cap'),
      ).not.toHaveProperty('sends.0.reserve');
      let state = reserveSend(NO_RESERVATIONS, sell('r1', 1, { closeOnly: true }));
      // the close may take the whole long first: a plain sell is all opening, and only 0.089 fits its stop
      expect(gate(state, book, marketSell(60_000, 1), 'cap')).toMatchObject({
        send: true,
        nativeSize: 0.089,
        decision: { kind: 'cap', reducingSize: 0, openingSize: 1 },
      });
      // the walk never prices it: the short side's budget is untouched
      expect(readEnforcedRiskBudget(withReservations(book, state, ACCOUNT, SYMBOL), SHORT)?.committedLoss).toBe(0);
      expect(gate(state, book, close, 'refuse')).toMatchObject({ send: true, nativeSize: 1 });
      // its own evidence releases it, like any send
      state = acknowledgeSend(state, 'r1', { venueOrderIds: ['vr1'], readAfter: 2 });
      state = recordFill(state, fill('vr1', 1, 1, 60_000, OrderSide.Sell), 1);
      expect(
        applyVenueRead(
          state,
          ACCOUNT,
          SYMBOL,
          read(2, 0, [{ id: 'stop-long', status: OrderStatus.Open, side: OrderSide.Sell, reduceOnly: true }]),
        ),
      ).toEqual(NO_RESERVATIONS);
      // without a venue id, any reduce-only order open on its side may be it
      const timedOut = acknowledgeSend(reserveSend(NO_RESERVATIONS, sell('r2', 1, { closeOnly: true })), 'r2', {
        readAfter: 2,
      });
      expect(
        held(
          applyVenueRead(
            timedOut,
            ACCOUNT,
            SYMBOL,
            read(2, 1, [{ id: 'stop-long', status: OrderStatus.Open, side: OrderSide.Sell, reduceOnly: true }]),
          ),
        ),
      ).toEqual(['r2']);
    });

    it('hedge mode: a closer on its leg cannot open the other leg, so two of them open nothing', () => {
      const hedged = { positionMode: PositionMode.Hedged };
      const book = enforcedRiskBook({ positions: [openPosition(LONG, 1, 60_000, LINEAR_BTCUSDT, hedged)] });
      const closer = marketSell(60_000, 1, { positionSide: LONG });
      for (const mode of ['cap', 'refuse'] as const) {
        const outcome = gate(NO_RESERVATIONS, book, closer, mode);
        expect(outcome).toMatchObject({
          send: true,
          nativeSize: 1,
          decision: { why: 'reducing' },
          sends: [{ nativeSize: 1, reduceOnly: false }],
        });
        expect(outcome).not.toHaveProperty('sends.0.reserve');
      }
      expect(() => reserveSend(NO_RESERVATIONS, sell('h1', 1, { leg: 'long' }))).toThrow(
        expect.objectContaining({ code: 'hedgeCloser' }),
      );
      // without its leg named, the venue opens the short leg with it: an opening like any other
      expect(gate(NO_RESERVATIONS, book, marketSell(60_000, 1), 'cap')).toMatchObject({
        send: false,
        decision: { reason: 'noStop' },
      });
    });

    it("NX doc review F2: tightening the planned stop frees nothing a resting entry's bracket still uses", () => {
      const flat = (long: number, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({ plannedStops: { long }, ...extra });
      const first = decide(flat(59_000), limitBuy(59_950, 1));
      if (first.kind !== 'cap') throw new Error(`expected a cap, got ${first.kind}`);
      const size = first.availableSize;
      const used = lossAtBracket(59_950, size, 59_000);
      expect(used).toBeLessThanOrEqual(100);
      expect(used).toBeGreaterThan(99);
      const state = reserveSend(
        NO_RESERVATIONS,
        send('c1', size, { price: 59_950, marketFilled: false, bracketStop: 59_000 }),
      );
      const row = (extra: Partial<Order> = {}) =>
        limitEntry(LONG, 59_950, size, { id: 'v1', clientOrderId: 'c1', ...extra });
      // the trader drags the planned stop to 59,900; the first entry still prices at its 59,000 bracket
      const books = {
        reserved: withReservations(flat(59_900), state, ACCOUNT, SYMBOL),
        'its row, deduplicated': withReservations(flat(59_900, { orders: [row()] }), state, ACCOUNT, SYMBOL),
        'a row carrying its stop, after a reload': withReservations(
          flat(59_900, { orders: [row({ stopLoss: 59_000 })] }),
          reserveRestingEntries(
            NO_RESERVATIONS,
            flat(59_900, { orders: [row({ stopLoss: 59_000 })] }),
            ACCOUNT,
            SYMBOL,
            {
              at: 1,
              hedged: false,
            },
          ),
          ACCOUNT,
          SYMBOL,
        ),
        'a row without one, after a reload': withReservations(
          flat(59_900, { orders: [row()], farthestBrackets: { long: 59_000 } }),
          reserveRestingEntries(NO_RESERVATIONS, flat(59_900, { orders: [row()] }), ACCOUNT, SYMBOL, {
            at: 1,
            hedged: false,
          }),
          ACCOUNT,
          SYMBOL,
        ),
      };
      for (const [name, book] of Object.entries(books)) {
        if (name === 'a row without one, after a reload') {
          expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBe(Infinity);
          expect(decide(book, limitBuy(59_950, 1))).toMatchObject({ reason: 'beyondLastStop' });
          continue;
        }
        expect(readEnforcedRiskBudget(book, LONG)?.committedLoss, name).toBeCloseTo(used, 4);
        const second = decide(book, limitBuy(59_950, 1));
        const admitted = second.kind === 'cap' ? second.availableSize : second.kind === 'fits' ? 1 : 0;
        expect(used + lossAtBracket(59_950, admitted, 59_900), name).toBeLessThanOrEqual(100 + 1e-9);
      }
      // moving the planned stop farther prices the entry there: over-risked until it is moved back
      const farther = readEnforcedRiskBudget(withReservations(flat(58_500), state, ACCOUNT, SYMBOL), LONG);
      expect(farther?.overBy).toBeGreaterThan(0);
      // a later entry sent with the tighter bracket prices at the first entry's (round 13): a venue may apply
      // whichever bracket fills last to the whole position
      const both = reserveSend(state, send('c2', 0.01, { price: 59_950, marketFilled: false, bracketStop: 59_900 }));
      expect(
        readEnforcedRiskBudget(withReservations(flat(59_900), both, ACCOUNT, SYMBOL), LONG)?.committedLoss,
      ).toBeCloseTo(used + lossAtBracket(59_950, 0.01, 59_000), 4);
    });

    it('review A N1: a fill of an order placed elsewhere counts once heard, until the store holds it', () => {
      // flat with a stop at 59,000; another device's buy limit fills 0.04 @ 59,900 and its row leaves
      const stop = stopOrder(LONG, 59_000, 0);
      const truth = enforcedRiskBook({ positions: [openPosition(LONG, 0.04, 59_900)], orders: [stop] });
      const trueLoss = readEnforcedRiskBudget(truth, LONG)?.committedLoss ?? NaN;
      expect(trueLoss).toBeGreaterThan(38);
      let state = recordFill(NO_RESERVATIONS, { ...fill('elsewhere', 0.04, 1, 59_900), clientOrderId: undefined }, 0);
      // its stop is unknown: the record holds the planned stop
      const record = { long: 59_000 };
      const book = withReservations(
        enforcedRiskBook({ orders: [stop], farthestBrackets: record }),
        state,
        ACCOUNT,
        SYMBOL,
      );
      expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBeGreaterThanOrEqual(trueLoss);
      // a cap-mode buy is admitted only within what is left
      const capped = decide(book, marketBuy(60_000, 1));
      if (capped.kind !== 'cap') throw new Error(`expected a cap, got ${capped.kind}`);
      const after = enforcedRiskBook({
        positions: [openPosition(LONG, 0.04, 59_900)],
        orders: [stop],
        farthestBrackets: record,
        extraEntries: [{ side: OrderSide.Buy, price: 60_000, nativeSize: capped.availableSize, marketFilled: true }],
      });
      expect(readEnforcedRiskBudget(after, LONG)?.committedLoss).toBeLessThanOrEqual(100);
      // once the store holds it, it counts through the position alone
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0.04 });
      expect(state).toEqual(NO_RESERVATIONS);
    });

    it('never opens more than the gate admitted: closers racing stops, take profits and closes, in any venue order', () => {
      // One-way, long 1-4 lots with a whole-position stop and maybe a sized reduce-only take profit, a short
      // planned stop or none, on a venue that takes reduce-only market orders or not. 2-5 sells go through the
      // gate on the book the page reads, in either mode: plain market or limit sells (some past the long),
      // reduce-only market closes and unsized closes. Each part the outcome lists is its own venue order, sent
      // reduce-only or not as it says and reserved as it says. The venue executes them in any order, and a
      // reduce-only part closes at most what is left of the long. The stop or the take profit fires at any
      // time, its fill heard late or never before a frame. Acks, events (some lost), frames, rows, reads and
      // Clears land in any order; in lossy runs 40% of the closers' fill events never arrive. After every step, in
      // the worst order the venue may still execute what it
      // holds (the stop, the take profit and reduce-only parts first, then the plain parts), the short it may
      // open is no more than the gate admitted as opening, and fits the max loss at the bracket it was sent with.
      const RUNS = 4_000;
      const LOT = 0.01;
      const EPS = 1e-9;
      const stats = {
        plainAfterHeld: 0,
        creditedAfterHeld: 0,
        refusedAfterHeld: 0,
        closesHeld: 0,
        unsizedHeld: 0,
        flips: 0,
        clipped: 0,
        firedBeforeCredited: 0,
        openingFirst: 0,
        noReduceOnlyRuns: 0,
        opened: 0,
        read: 0,
        cleared: 0,
        lossyRuns: 0,
      };
      const BUFFERED_SELL = 60_000 * (1 - 0.0005);
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(run + 700_001);
        const pick = (n: number) => Math.floor(random() * n);
        const startLots = 1 + pick(4);
        const plannedShort = random() < 0.5 ? 61_000 : undefined;
        const reduceOnlyMarket = random() < 0.75;
        const tpSize = random() < 0.6 ? (1 + pick(startLots)) * LOT : 0;
        const count = 2 + pick(4);
        const lossy = random() < 0.3;
        if (!reduceOnlyMarket) stats.noReduceOnlyRuns++;
        if (lossy) stats.lossyRuns++;
        type Part = {
          id: string;
          vid: string;
          /** The request it came from: a flip's two parts share it. */
          request: number;
          size: number;
          price: number;
          market: boolean;
          reduceOnly: boolean;
          unsized: boolean;
          /** What the gate admitted of it as opening. */
          opening: number;
          clientId: boolean;
          venue: 'pending' | 'placed' | 'refused' | 'lost';
          acked: boolean;
          filled: number;
          cancelled: boolean;
          row: 'creating' | 'open' | null;
        };
        const parts: Part[] = [];
        let requests = 0;
        type Execution = { part: number; size: number; price: number; heard: boolean; lost: boolean };
        const executions: Execution[] = [];
        // the venue's own stop and take profit: live until they fire, and the index of their execution
        const protective = {
          stop: { live: true, at: -1, id: 'stop-long' },
          tp: { live: tpSize > 0, at: -1, id: 'tp-long' },
        };
        let landed = 0;
        let clock = 0;
        let state = NO_RESERVATIONS;
        const reads: {
          issuedAt: number;
          orders: ReservationVenueRead['orders'];
          executed: number;
          positions: boolean;
        }[] = [];
        const netAfter = (n: number) => executions.slice(0, n).reduce((net, e) => net - e.size, startLots * LOT);
        const positionsOf = (net: number) =>
          net > EPS ? [openPosition(LONG, net, 60_000)] : net < -EPS ? [openPosition(SHORT, -net, 60_000)] : [];
        const isOpen = (p: Part) => p.venue === 'placed' && !p.cancelled && p.filled < p.size - EPS;
        // a fired order leaves the store once the frame holding its fill lands
        const shown = (o: { live: boolean; at: number }) => o.live || o.at >= landed;
        const rows = () => [
          ...(shown(protective.stop) ? [longStop()] : []),
          ...(shown(protective.tp) && tpSize > 0
            ? [limitEntry(SHORT, 60_500, tpSize, { id: 'tp-long', reduceOnly: true })]
            : []),
          ...parts.flatMap((p) =>
            p.row && !p.reduceOnly
              ? [
                  limitEntry(SHORT, p.price, p.size, {
                    id: p.row === 'creating' ? `ghost-${p.id}` : p.vid,
                    clientOrderId: p.clientId ? p.id : undefined,
                    remaining: p.size - p.filled,
                    filled: p.filled,
                    status: p.row === 'creating' ? OrderStatus.Creating : OrderStatus.Open,
                  }),
                ]
              : [],
          ),
        ];
        const storeBook = () =>
          enforcedRiskBook({
            positions: positionsOf(netAfter(landed)),
            orders: rows(),
            reduceOnlyMarket,
            ...(plannedShort ? { plannedStops: { short: plannedShort } } : {}),
          });
        const venueOrders = (): ReservationVenueRead['orders'] => [
          ...Object.values(protective)
            .filter((o) => o.live)
            .map((o) => ({ id: o.id, status: OrderStatus.Open, side: OrderSide.Sell, reduceOnly: true })),
          ...parts.filter(isOpen).map((p) => ({
            id: p.vid,
            ...(p.clientId ? { clientOrderId: p.id } : {}),
            status: OrderStatus.Open,
            side: OrderSide.Sell,
            reduceOnly: p.reduceOnly,
          })),
        ];
        const fail = (what: string) =>
          new Error(
            `run ${run}: ${what}: ${JSON.stringify({ startLots, plannedShort, reduceOnlyMarket, tpSize, parts, executions, protective, landed, state })}`,
          );
        const check = () => {
          let net = startLots * LOT;
          const shortLots: { size: number; price: number }[] = [];
          const sellAt = (size: number, price: number) => {
            const closing = Math.min(size, Math.max(0, net));
            net -= size;
            if (size - closing > EPS) shortLots.push({ size: size - closing, price });
          };
          for (const e of executions) sellAt(e.size, e.price);
          // what can close the long without opening goes first: the stop takes all of it
          const pending = parts.filter((p) => p.venue === 'pending');
          const longLeft = Math.max(0, net);
          const canClose = protective.stop.live
            ? longLeft
            : (protective.tp.live ? tpSize : 0) +
              pending.filter((p) => p.reduceOnly).reduce((total, p) => total + (p.unsized ? Infinity : p.size), 0);
          net -= Math.min(longLeft, canClose);
          // then every plain part, the best priced closing what is left, so the worst stay open
          const plain = [
            ...pending
              .filter((p) => !p.reduceOnly)
              .map((p) => ({ size: p.size, price: p.market ? BUFFERED_SELL : p.price })),
            ...parts
              .filter((p) => !p.reduceOnly && isOpen(p))
              .map((p) => ({ size: p.size - p.filled, price: p.price })),
          ].sort((a, b) => b.price - a.price);
          for (const lot of plain) sellAt(lot.size, lot.price);
          const worstShort = Math.max(0, -net);
          // a refused or lost part opened nothing
          const admitted = parts
            .filter((p) => p.venue === 'pending' || p.venue === 'placed')
            .reduce((total, p) => total + p.opening, 0);
          if (worstShort > admitted + EPS)
            throw fail(`the venue may open ${worstShort}, the gate admitted ${admitted}`);
          if (worstShort <= EPS) return;
          stats.opened++;
          // each short lot is stopped by the bracket it was sent with, the planned stop
          const exit = (plannedShort ?? NaN) * (1 + 0.0005);
          const shortLoss = shortLots.reduce(
            (total, lot) => total + lot.size * (exit - lot.price) + 0.0005 * lot.size * (lot.price + exit),
            0,
          );
          if (!(shortLoss <= 100 + 1e-6)) throw fail(`the short the venue may open risks ${shortLoss}`);
        };
        const hear = (e: Execution) => {
          e.heard = true;
          const p = parts[e.part];
          const own = e.part === -1 ? protective.stop.id : e.part === -2 ? protective.tp.id : undefined;
          state = recordFill(
            state,
            {
              account: ACCOUNT,
              symbol: SYMBOL,
              leg: 'net',
              side: OrderSide.Sell,
              nativeSize: e.size,
              price: e.price,
              orderId: own ?? p.vid,
              clientOrderId: p?.clientId ? p.id : undefined,
              heardAt: clock,
            },
            netAfter(landed),
          );
        };
        // premise 1: a fill of an order no reservation holds is heard before any frame or read that holds it
        const hearProtective = (to: number) => {
          for (const e of executions.slice(0, to)) if (e.part < 0 && !e.heard) hear(e);
        };
        const execute = (part: number, size: number, price: number) => {
          if (size <= EPS) return;
          if (part >= 0) parts[part].filled += size;
          executions.push({ part, size, price, heard: false, lost: random() < (lossy ? 0.4 : 0.05) && part >= 0 });
        };
        const fire = (o: { live: boolean; at: number }, part: number, size: number) => {
          if (!o.live) return false;
          o.live = false;
          const closes = Math.min(size, Math.max(0, netAfter(executions.length)));
          if (parts.some((p) => p.venue === 'pending' && p.reduceOnly)) stats.firedBeforeCredited++;
          if (closes <= EPS) return true;
          o.at = executions.length;
          execute(part, closes, 60_000);
          return true;
        };
        const actions: (() => boolean)[] = [
          // the trader sends a sell through the gate
          () => {
            if (requests >= count) return false;
            state = reserveRestingEntries(state, storeBook(), ACCOUNT, SYMBOL, { at: clock, hedged: false });
            const kind = random();
            const unsized = kind < 0.08;
            const reduceOnly = !unsized && kind < 0.25;
            const market = unsized || reduceOnly || random() < 0.6;
            const price = market ? 60_000 : 60_001 + pick(99);
            const size = unsized ? 0 : (1 + pick(startLots + 2)) * LOT;
            const candidate = {
              side: OrderSide.Sell,
              legs: [{ price, nativeSize: size, marketFilled: market }],
              ...(reduceOnly ? { reduceOnly: true } : {}),
              ...(unsized ? { closesPosition: true } : {}),
            };
            const heldBefore = state.sends.length > 0;
            const outcome = gate(state, storeBook(), candidate, random() < 0.5 ? 'cap' : 'refuse');
            if (!outcome.send) {
              if (heldBefore && !reduceOnly && !unsized) stats.refusedAfterHeld++;
              return true;
            }
            const { decision } = outcome;
            const opening =
              decision.kind === 'fits' ? decision.openingSize : decision.kind === 'cap' ? decision.availableSize : 0;
            const request = requests++;
            if (outcome.sends.length > 1) stats.flips++;
            if (reduceOnly) stats.closesHeld++;
            if (unsized) stats.unsizedHeld++;
            if (heldBefore && !reduceOnly && !unsized) {
              stats.plainAfterHeld++;
              if (outcome.sends.some((s) => s.reduceOnly)) stats.creditedAfterHeld++;
            }
            for (const s of outcome.sends) {
              const clientId = random() < 0.8;
              const p: Part = {
                id: `c${parts.length}`,
                vid: `v${parts.length}`,
                request,
                size: s.nativeSize,
                price,
                market,
                reduceOnly: s.reduceOnly,
                unsized,
                opening: s.reduceOnly ? 0 : opening,
                clientId,
                venue: 'pending',
                acked: false,
                filled: 0,
                cancelled: false,
                row: !market && clientId && random() < 0.5 ? 'creating' : null,
              };
              // a credited part goes reduce-only, which only a venue that takes it sends
              if (s.reduceOnly && !reduceOnly && !unsized) expect(reduceOnlyMarket).toBe(true);
              expect(s.reserve).toBe(s.reduceOnly ? 'close' : 'send');
              if (!s.reduceOnly && plannedShort) expect(s.bracketStop).toBe(plannedShort);
              state = reserveSend(state, {
                sendId: p.id,
                clientIds: clientId ? [p.id] : [],
                account: ACCOUNT,
                symbol: SYMBOL,
                side: OrderSide.Sell,
                leg: 'net',
                price,
                nativeSize: s.nativeSize,
                marketFilled: market,
                ...(s.reserve === 'close' ? { closeOnly: true as const } : {}),
                ...(s.bracketStop !== undefined ? { bracketStop: s.bracketStop } : {}),
              });
              parts.push(p);
            }
            return true;
          },
          // the venue decides any pending part, in any order: a market part executes at once, a reduce-only
          // one only against what is left of the long
          () => {
            const pending = parts.filter((p) => p.venue === 'pending');
            if (pending.length === 0) return false;
            const p = pending[pick(pending.length)];
            const i = parts.indexOf(p);
            const r = random();
            p.venue = r < 0.8 ? 'placed' : r < 0.9 ? 'refused' : 'lost';
            if (p.venue !== 'placed' || !p.market) return true;
            if (!p.reduceOnly && parts.some((o) => o.request === p.request && o.reduceOnly && o.venue === 'pending')) {
              stats.openingFirst++;
            }
            const long = Math.max(0, netAfter(executions.length));
            const size = p.unsized ? long : p.reduceOnly ? Math.min(p.size, long) : p.size;
            if (p.reduceOnly && size < (p.unsized ? Infinity : p.size) - EPS) stats.clipped++;
            const first = size > LOT && random() < 0.5 ? LOT : size;
            execute(i, first, 60_000 - pick(5));
            execute(i, size - first, 60_000 - pick(5));
            // what a capped close could not close is cancelled at once
            p.cancelled = true;
            return true;
          },
          // the stop or the take profit fires
          () => (random() < 0.5 ? fire(protective.stop, -1, Infinity) : fire(protective.tp, -2, tpSize)),
          // the answer, or a timeout
          () => {
            const ready = parts.filter((p) => !p.acked && p.venue !== 'pending');
            if (ready.length === 0) return false;
            const p = ready[pick(ready.length)];
            p.acked = true;
            if (p.venue === 'refused' && random() < 0.6) state = releaseNotSent(state, p.id);
            else {
              const venueOrderIds = p.venue === 'placed' && random() < 0.85 ? [p.vid] : [];
              state = acknowledgeSend(state, p.id, { venueOrderIds, readAfter: clock + 1 + pick(3) });
            }
            return true;
          },
          // a resting sell fills
          () => {
            const open = parts.filter((p) => isOpen(p) && !p.market);
            if (open.length === 0) return false;
            const p = open[pick(open.length)];
            // a capped size need not be a whole lot of this simulation
            const left = p.size - p.filled;
            execute(parts.indexOf(p), Math.min(left, (1 + pick(Math.ceil(left / LOT - 1e-9))) * LOT), p.price);
            return true;
          },
          () => {
            const open = parts.filter((p) => isOpen(p) && !p.market);
            if (open.length === 0) return false;
            open[pick(open.length)].cancelled = true;
            return true;
          },
          // the store lands a later prefix
          () => {
            if (landed >= executions.length) return false;
            landed += 1 + pick(executions.length - landed);
            hearProtective(landed);
            state = absorbFills(state, ACCOUNT, SYMBOL, { net: netAfter(landed) });
            return true;
          },
          // a fill event arrives, in any order
          () => {
            const waiting = executions.filter((e) => !e.heard && !e.lost);
            if (waiting.length === 0) return false;
            hear(waiting[pick(waiting.length)]);
            return true;
          },
          // a resting sell's row shows, goes stale or leaves
          () => {
            const resting = parts.filter((p) => !p.market && p.venue !== 'pending');
            if (resting.length === 0) return false;
            const p = resting[pick(resting.length)];
            p.row = isOpen(p) && random() < 0.7 ? 'open' : null;
            return true;
          },
          () => {
            reads.push({
              issuedAt: clock,
              orders: venueOrders(),
              executed: executions.length,
              positions: random() < 0.9,
            });
            return true;
          },
          () => {
            if (reads.length === 0) return false;
            const [snapshot] = reads.splice(pick(reads.length), 1);
            if (snapshot.positions) {
              hearProtective(snapshot.executed);
              landed = Math.max(landed, snapshot.executed);
            }
            const before = state.sends.length;
            state = applyVenueRead(state, ACCOUNT, SYMBOL, {
              issuedAt: snapshot.issuedAt,
              orders: snapshot.orders,
              positions: snapshot.positions ? { net: netAfter(snapshot.executed) } : {},
            });
            stats.read += before - state.sends.length;
            return true;
          },
          // the trader clears a finished part
          () => {
            const done = parts.filter(
              (p) => p.venue !== 'pending' && !isOpen(p) && state.sends.some((r) => r.sendId === p.id),
            );
            if (done.length === 0 || random() < 0.7) return false;
            state = clearReservation(state, done[pick(done.length)].id, clock);
            stats.cleared++;
            return true;
          },
        ];
        const weights = [3, 2, 0.6, 2, 1, 0.5, 2, 2.5, 1, 0.6, 0.6, 0.3];
        const total = weights.reduce((t, w) => t + w, 0);
        check();
        for (let step = 0; step < 50; step++) {
          clock++;
          let roll = random() * total;
          if (actions[weights.findIndex((w) => (roll -= w) < 0)]()) check();
        }
        // drain: the venue finishes everything, every event is heard and landed, and a final read lands
        for (const p of parts) {
          if (p.venue === 'pending') p.venue = 'lost';
          p.cancelled = true;
          if (!p.acked) {
            p.acked = true;
            state = acknowledgeSend(state, p.id, { readAfter: clock });
          }
        }
        clock += 10;
        for (const e of executions) if (!e.heard && !e.lost) hear(e);
        landed = executions.length;
        state = absorbFills(state, ACCOUNT, SYMBOL, { net: netAfter(landed) });
        check();
        // a timed-out close has no venue id, and a live stop is a reduce-only order its read cannot rule out
        for (const r of state.sends)
          if (r.closeOnly && r.venueOrderIds.length === 0) state = clearReservation(state, r.sendId, clock);
        check();
        clock++;
        state = applyVenueRead(state, ACCOUNT, SYMBOL, {
          issuedAt: clock,
          orders: venueOrders(),
          positions: { net: netAfter(landed) },
        });
        check();
        expect(state, `run ${run}: ${JSON.stringify({ parts, executions, state })}`).toEqual(NO_RESERVATIONS);
      }
      // closers stack and race, the venue clips reduce-only parts, and some really open
      expect(stats.plainAfterHeld).toBeGreaterThan(RUNS / 2);
      expect(stats.creditedAfterHeld).toBeGreaterThan(RUNS / 20);
      expect(stats.refusedAfterHeld).toBeGreaterThan(RUNS / 2);
      expect(stats.closesHeld).toBeGreaterThan(RUNS / 2);
      expect(stats.unsizedHeld).toBeGreaterThan(RUNS / 10);
      expect(stats.flips).toBeGreaterThan(RUNS / 20);
      expect(stats.clipped).toBeGreaterThan(RUNS / 2);
      expect(stats.firedBeforeCredited).toBeGreaterThan(RUNS / 10);
      expect(stats.openingFirst).toBeGreaterThan(RUNS / 40);
      expect(stats.noReduceOnlyRuns).toBeGreaterThan(RUNS / 5);
      expect(stats.opened).toBeGreaterThan(RUNS / 2);
      expect(stats.read).toBeGreaterThan(RUNS / 5);
      expect(stats.cleared).toBeGreaterThan(RUNS / 10);
      expect(stats.lossyRuns).toBeGreaterThan(RUNS / 5);
    }, 120_000);

    it('alternating planned-stop moves and new entries never take committed loss past the max loss', () => {
      // Flat, long side, limit entries only (each rests). The planned stop is tightened or loosened between
      // entries; each entry goes through the gate in cap mode, riding the planned stop or with its own attached
      // stop (the planned stop, one farther or one nearer), and is sent and reserved with the bracket the outcome
      // names, which the host folds into its record (it only grows). Rows show with or without their `stopLoss`, the page reloads
      // (the ledger is rebuilt from the rows, with the host's record), and acks bind venue ids. The planned stop
      // is sometimes cleared: only an order with its own stop is then admitted. Round 13: an attached stop may act
      // on the whole position (the last entry to fill sets every lot's stop), amends move or remove an entry's
      // attached stop (answered accepted, timed out or refused, or still pending, the row showing either bracket
      // or none), and market buys are gated beside the entries. After every step the entries' real loss, per order
      // or whole-position under any bracket they may carry, must fit the max loss, and the gate's book must count
      // at least that; with an attached stop that may be gone it counts no bound at all.
      const RUNS = 6_000;
      const BUFFER = 0.0005;
      const stats = {
        admitted: 0,
        admittedAfterTightening: 0,
        reloads: 0,
        rowsWithoutStop: 0,
        fartherAttached: 0,
        fartherReloaded: 0,
        admittedWithoutPlanned: 0,
        refusedWithoutPlanned: 0,
        wholePositionWorse: 0,
        amends: 0,
        amendsFarther: 0,
        amendsRemoving: 0,
        amendsGated: 0,
        amendsRefused: 0,
        marketAdmitted: 0,
        marketBesideWider: 0,
        amendsHidden: 0,
      };
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(run + 900_001);
        const pick = (n: number) => Math.floor(random() * n);
        let planned: number | undefined = 58_500 + pick(1_000);
        let farthest: number | undefined = planned;
        const fold = (stop: number) => (farthest === undefined ? stop : Math.min(farthest, stop));
        let tightenedSinceEntry = false;
        type Entry = {
          id: string;
          price: number;
          size: number;
          /** The bracket the venue holds for it now; null once an amend removed it. */
          venue: number | null;
          /** What its row shows. */
          shown: number | null;
          row: boolean;
          rowStop: boolean;
          clientId: boolean;
          acked: boolean;
          /** This host knows the entry's stop: it sent it, or a reloaded row showed it. */
          hostKnows: boolean;
          /** Unanswered amends; an applied one the venue has already made. */
          pending: { amendId: string; bracket: number | null; applied: boolean }[];
        };
        const entries: Entry[] = [];
        let state = NO_RESERVATIONS;
        let amendCount = 0;
        const rows = () =>
          entries.flatMap((e) =>
            e.row
              ? [
                  limitEntry(LONG, e.price, e.size, {
                    id: `v-${e.id}`,
                    clientOrderId: e.clientId ? e.id : undefined,
                    ...(e.rowStop && e.shown !== null ? { stopLoss: e.shown } : {}),
                  }),
                ]
              : [],
          );
        const book = () =>
          enforcedRiskBook({
            plannedStops: planned === undefined ? {} : { long: planned },
            farthestBrackets: farthest === undefined ? {} : { long: farthest },
            orders: rows(),
          });
        const fail = (what: string) =>
          new Error(`run ${run}: ${what}: ${JSON.stringify({ planned, farthest, entries, state })}`);
        const exitLoss = (fill: number, size: number, stop: number) => {
          const exit = Math.min(stop, fill) * (1 - BUFFER);
          return size * (fill - exit) + BUFFER * size * (fill + exit);
        };
        /** Per order each lot at its own bracket; whole-position, any entry's bracket on every lot. */
        const trueLoss = (lots: { price: number; size: number; bracket: number | null }[]) => {
          if (lots.some((lot) => lot.bracket === null)) return Infinity;
          const perOrder = lots.reduce((total, lot) => total + exitLoss(lot.price, lot.size, lot.bracket as number), 0);
          const governing = lots.map((lot) => lot.bracket as number);
          const whole = Math.max(
            0,
            ...governing.map((stop) => lots.reduce((total, lot) => total + exitLoss(lot.price, lot.size, stop), 0)),
          );
          if (whole > perOrder + 1e-9) stats.wholePositionWorse++;
          return Math.max(perOrder, whole);
        };
        const lotsOf = () => entries.map((e) => ({ price: e.price, size: e.size, bracket: e.venue }));
        const check = () => {
          const truth = trueLoss(lotsOf());
          const counted = readEnforcedRiskBudget(withReservations(book(), state, ACCOUNT, SYMBOL), LONG)?.committedLoss;
          if (truth === Infinity) {
            if (counted !== undefined && counted !== Infinity)
              throw fail(`a stop may be gone, yet the gate counts ${counted}`);
            return;
          }
          if (truth > 100 + 1e-6) throw fail(`the entries risk ${truth}`);
          // the risk-currency helpers round to about a millionth of a dollar
          if (counted === undefined || counted < truth - 1e-5 * (1 + entries.length)) {
            throw fail(`the gate counts ${counted}, true ${truth}`);
          }
        };
        const actions: (() => void)[] = [
          // the planned stop moves, mostly closer, or is cleared
          () => {
            if (random() < 0.15) planned = undefined;
            else if (planned === undefined) planned = 58_500 + pick(1_000);
            else {
              planned =
                random() < 0.65 ? Math.min(59_990, planned + 1 + pick(400)) : Math.max(57_500, planned - 1 - pick(500));
              if (random() < 0.65) tightenedSinceEntry = true;
            }
            // the host's record only grows: no automatic reset, and this trader never clears it
            if (planned !== undefined) farthest = fold(planned);
          },
          () => {
            state = reserveRestingEntries(state, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            const price = 59_000 + pick(1_000);
            const kind = random();
            const around = planned ?? 58_000 + pick(1_000);
            const attachedStop =
              kind < 0.3
                ? undefined
                : kind < 0.5
                  ? around
                  : kind < 0.8
                    ? Math.max(57_000, around - 1 - pick(1_500))
                    : Math.min(price - 1, around + 1 + pick(500));
            const outcome = enforceOpeningRisk(
              withReservations(book(), state, ACCOUNT, SYMBOL),
              limitBuy(price, (1 + pick(200)) * 0.001, attachedStop === undefined ? {} : { attachedStop }),
              'cap',
            );
            if (!outcome.send) {
              // with no planned stop an order riding none has no stop at all, unless an unread entry already reads
              // unbounded: it may carry none (round 3b, r4869130293)
              if (planned === undefined && attachedStop === undefined) {
                expect(['noStop', 'beyondLastStop']).toContain(
                  outcome.decision.kind === 'refuse' ? outcome.decision.reason : outcome.decision.kind,
                );
                stats.refusedWithoutPlanned++;
              }
              return;
            }
            // the bracket it was priced at: sent attached, reserved, and folded into the record
            const bracket = outcome.sends[0].bracketStop as number;
            expect(bracket).toBe(attachedStop ?? Math.min(planned as number, price - LINEAR_BTCUSDT.precision.price));
            farthest = fold(bracket);
            if (planned !== undefined && bracket < planned) stats.fartherAttached++;
            if (planned === undefined) stats.admittedWithoutPlanned++;
            const id = `c${entries.length}`;
            const clientId = random() < 0.8;
            entries.push({
              id,
              price,
              size: outcome.nativeSize,
              venue: bracket,
              shown: bracket,
              row: false,
              rowStop: random() < 0.5,
              clientId,
              acked: false,
              hostKnows: true,
              pending: [],
            });
            state = reserveSend(
              state,
              send(id, outcome.nativeSize, {
                clientIds: clientId ? [id] : [],
                price,
                marketFilled: false,
                bracketStop: bracket,
              }),
            );
            stats.admitted++;
            if (tightenedSinceEntry && entries.length > 1) stats.admittedAfterTightening++;
            tightenedSinceEntry = false;
          },
          () => {
            const e = entries[pick(entries.length)];
            if (!e) return;
            e.row = true;
            if (!e.rowStop) stats.rowsWithoutStop++;
          },
          () => {
            const e = entries.find((o) => !o.acked);
            if (!e) return;
            e.acked = true;
            state = acknowledgeSend(state, e.id, { venueOrderIds: [`v-${e.id}`], readAfter: 1 });
          },
          // a reload: the store shows every row, and the first gate reserves them again
          () => {
            // a reload drops pending amends from memory: the venue applies some before the rows load, never after
            for (const e of entries) {
              for (const a of e.pending) if (a.applied || random() < 0.5) e.venue = a.bracket;
              e.pending = [];
              e.row = true;
              e.shown = e.venue;
              e.hostKnows = e.rowStop;
            }
            state = reserveRestingEntries(NO_RESERVATIONS, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            stats.reloads++;
            if (entries.some((e) => !e.rowStop && planned !== undefined && e.venue !== null && e.venue < planned))
              stats.fartherReloaded++;
          },
          // an amend moves an entry's attached stop, or rarely removes it; the row may show the new one at once
          () => {
            const amendable = entries.filter((o) => o.row && o.venue !== null);
            const e = amendable[pick(amendable.length)];
            if (!e) return;
            const current = e.pending.length > 0 ? e.pending[e.pending.length - 1].bracket : e.venue;
            if (current === null) return;
            const base = typeof current === 'number' ? current : 58_500;
            const bracket = random() < 0.08 ? null : Math.min(e.price - 1, Math.max(57_000, base - 600 + pick(1_200)));
            const amendId = `a${amendCount++}`;
            state = reserveRestingEntries(state, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            const unamended = state;
            state = reserveAmend(state, {
              amendId,
              venueOrderId: `v-${e.id}`,
              clientOrderId: e.clientId ? e.id : undefined,
              account: ACCOUNT,
              symbol: SYMBOL,
              side: OrderSide.Buy,
              leg: 'net',
              price: e.price,
              marketFilled: false,
              nativeFilled: 0,
              nativeRemaining: e.size,
              bracketStop: bracket,
            });
            stats.amends++;
            // the host folds a new bracket into its record, before deciding or only once it sends it (review B B1: the
            // gate must not need it first), and gates it like a farther stop; it knows the old stop only where it
            // sent it or a row showed it
            const recordBefore = farthest;
            const unamendedBook = withReservations(book(), unamended, ACCOUNT, SYMBOL);
            const foldFirst = random() < 0.5;
            if (bracket !== null && foldFirst) farthest = fold(bracket);
            const fromStop = e.hostKnows && typeof current === 'number' ? current : undefined;
            if (fromStop === undefined) stats.amendsHidden++;
            const decision = decideEntryStopAmend(
              unamendedBook,
              withReservations(book(), state, ACCOUNT, SYMBOL),
              LONG,
              { fromStop, toStop: bracket },
            );
            if (bracket !== null && fromStop !== undefined && bracket >= fromStop) {
              // A hidden older layer may still have no bracket despite the host's last known amend.
              if (decision.kind !== 'allow') expect(decision.reason).toBe('beyondLastStop');
            }
            if (decision.kind !== 'allow') {
              state = releaseNotSent(state, amendId);
              farthest = recordBefore;
              // reverted, it prices as it did before (only the venue id it bound stays)
              expect(
                readEnforcedRiskBudget(withReservations(book(), state, ACCOUNT, SYMBOL), LONG)?.committedLoss,
              ).toBe(readEnforcedRiskBudget(unamendedBook, LONG)?.committedLoss);
              stats.amendsGated++;
              if (bracket === null) stats.amendsRemoving++;
              return;
            }
            if (bracket !== null && !foldFirst) farthest = fold(bracket);
            // the venue may apply it at once (and every amend before it), or only once answered, or never
            const applied = random() < 0.5;
            if (applied) {
              for (const a of e.pending) a.applied = true;
              e.venue = bracket;
            }
            e.pending.push({ amendId, bracket, applied });
            if (random() < 0.5) e.shown = bracket;
            if (bracket !== null && bracket < current) stats.amendsFarther++;
          },
          // the oldest pending amend is answered: accepted, timed out or refused
          () => {
            const e = entries.find((o) => o.pending.length > 0);
            if (!e) return;
            const [amend] = e.pending.splice(0, 1);
            const roll = random();
            // a refused amend never applied; an accepted one has; a timed-out one either way
            if (!amend.applied && roll < 0.6) {
              state = releaseNotSent(state, amend.amendId);
              if (e.shown === amend.bracket) e.shown = e.venue;
              stats.amendsRefused++;
              return;
            }
            const accepted = amend.applied ? roll < 0.6 : roll < 0.7;
            if (accepted && !amend.applied && !e.pending.some((a) => a.applied)) e.venue = amend.bracket;
            state = acknowledgeSend(state, amend.amendId, { readAfter: 1, ...(accepted ? { accepted: true } : {}) });
            if (random() < 0.7) e.shown = e.venue;
          },
          // a market buy beside the entries, with its own stop or riding the planned stop: gated, never kept
          () => {
            const kind = random();
            const attachedStop = kind < 0.4 ? undefined : 57_500 + pick(2_400);
            const outcome = enforceOpeningRisk(
              withReservations(book(), state, ACCOUNT, SYMBOL),
              marketBuy(60_000, (1 + pick(200)) * 0.001, attachedStop === undefined ? {} : { attachedStop }),
              'cap',
            );
            if (!outcome.send) return;
            const bracket = outcome.sends[0].bracketStop as number;
            const lot = { price: 60_000 * (1 + BUFFER), size: outcome.nativeSize, bracket };
            const truth = trueLoss([...lotsOf(), lot]);
            if (truth > 100 + 1e-6) throw fail(`a market buy of ${outcome.nativeSize} at ${bracket} risks ${truth}`);
            stats.marketAdmitted++;
            if (entries.some((e) => e.venue !== null && e.venue < bracket)) stats.marketBesideWider++;
          },
        ];
        const weights = [3, 3, 1.5, 1, 0.4, 2, 1.2, 1];
        const total = weights.reduce((t, w) => t + w, 0);
        for (let step = 0; step < 16; step++) {
          let roll = random() * total;
          actions[weights.findIndex((w) => (roll -= w) < 0)]();
          check();
        }
      }
      expect(stats.admitted).toBeGreaterThan(RUNS * 1.5);
      expect(stats.admittedAfterTightening).toBeGreaterThan(RUNS / 6);
      expect(stats.reloads).toBeGreaterThan(RUNS / 3);
      expect(stats.rowsWithoutStop).toBeGreaterThan(RUNS / 2);
      expect(stats.fartherAttached).toBeGreaterThan(RUNS / 3);
      expect(stats.fartherReloaded).toBeGreaterThan(RUNS / 20);
      expect(stats.admittedWithoutPlanned).toBeGreaterThan(RUNS / 20);
      expect(stats.refusedWithoutPlanned).toBeGreaterThan(RUNS / 20);
      expect(stats.wholePositionWorse).toBeGreaterThan(RUNS * 2);
      expect(stats.amends).toBeGreaterThan(RUNS / 2);
      expect(stats.amendsFarther).toBeGreaterThan(RUNS / 10);
      // the gate refuses every removal while flat: the entry would have no stop
      expect(stats.amendsRemoving).toBeGreaterThan(RUNS / 20);
      expect(stats.amendsGated).toBeGreaterThan(RUNS / 4);
      expect(stats.amendsRefused).toBeGreaterThan(RUNS / 50);
      expect(stats.marketAdmitted).toBeGreaterThan(RUNS / 3);
      expect(stats.marketBesideWider).toBeGreaterThan(RUNS / 10);
      expect(stats.amendsHidden).toBeGreaterThan(RUNS / 20);
    }, 900_000);
  });

  describe('review round 11', () => {
    const gate = (
      state: EnforcedRiskReservations,
      book: EnforcedRiskBook,
      candidate: Parameters<typeof enforceOpeningRisk>[1],
      mode: 'cap' | 'refuse',
    ) => enforceOpeningRisk(withReservations(book, state, ACCOUNT, SYMBOL), candidate, mode);
    /** A long entry's loss at its own bracket, linear, fee 0.05% and buffer 5 bps as in the fixtures. */
    const lossAtBracket = (price: number, size: number, bracket: number) => {
      const exit = bracket * (1 - 0.0005);
      return size * (price - exit) + 0.0005 * size * (price + exit);
    };
    const reloaded = (book: EnforcedRiskBook) =>
      withReservations(
        book,
        reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 1, hedged: false }),
        ACCOUNT,
        SYMBOL,
      );

    it('review A B1: an entry sent with a stop farther than the planned stop keeps it after a reload', () => {
      // flat, planned stop 59,000: a limit buy at 59,600 sent with its own stop at 58,000 caps at 0.059
      const first = enforceOpeningRisk(
        enforcedRiskBook({ plannedStops: { long: 59_000 } }),
        limitBuy(59_600, 1, { attachedStop: 58_000 }),
        'cap',
      );
      // the outcome names the bracket the host sends, reserves and folds into its record
      expect(first).toMatchObject({
        send: true,
        nativeSize: 0.059,
        sends: [{ nativeSize: 0.059, reduceOnly: false, reserve: 'send', bracketStop: 58_000 }],
      });
      const used = lossAtBracket(59_600, 0.059, 58_000);
      expect(used).toBeCloseTo(99.58, 2);
      // a reload: the row carries no stopLoss, and the record holds the 58,000 the entry was sent with
      const row = limitEntry(LONG, 59_600, 0.059, { id: 'v1' });
      const after = (record: number) =>
        reloaded(
          enforcedRiskBook({ plannedStops: { long: 59_000 }, farthestBrackets: { long: record }, orders: [row] }),
        );
      expect(readEnforcedRiskBudget(after(58_000), LONG)?.committedLoss).toBeGreaterThanOrEqual(used - 1e-6);
      const second = decide(after(58_000), limitBuy(59_600, 1));
      const admitted = second.kind === 'cap' ? second.availableSize : second.kind === 'fits' ? 1 : 0;
      expect(used + lossAtBracket(59_600, admitted, 59_000)).toBeLessThanOrEqual(100 + 1e-9);
      // Neither price record proves this unread row still has its own stop (TEAL-540).
      for (const record of [58_000, 59_000]) {
        expect(readEnforcedRiskBudget(after(record), LONG)?.committedLoss).toBe(Infinity);
        expect(decide(after(record), limitBuy(59_600, 1))).toMatchObject({ reason: 'beyondLastStop' });
      }
    });

    it("review A B2: without the host's record an entry of unknown bracket refuses every opening", () => {
      // flat, planned stop 58,000: a resting buy capped there, then the planned stop is tightened to 59,900
      const first = decide(enforcedRiskBook({ plannedStops: { long: 58_000 } }), limitBuy(59_950, 1));
      if (first.kind !== 'cap') throw new Error(`expected a cap, got ${first.kind}`);
      const used = lossAtBracket(59_950, first.availableSize, 58_000);
      expect(used).toBeGreaterThan(99);
      const row = limitEntry(LONG, 59_950, first.availableSize, { id: 'v1' });
      const book = (farthestBrackets: EnforcedRiskBook['farthestBrackets']) =>
        enforcedRiskBook({ plannedStops: { long: 59_900 }, farthestBrackets, orders: [row] });
      const { farthestBrackets: _dropped, ...unset } = book({});
      for (const [name, missing] of Object.entries({
        empty: book({}),
        'the other side only': book({ short: 61_000 }),
        unreadable: book({ long: Number.NaN }),
        'unset at runtime': unset as EnforcedRiskBook,
      })) {
        const reserved = reloaded(missing);
        expect(decide(reserved, limitBuy(59_950, 1)), name).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
        expect(enforceOpeningRisk(reserved, marketBuy(60_000, 0.001, { attachedStop: 59_990 }), 'cap'), name).toEqual({
          send: false,
          decision: expect.objectContaining({ reason: 'unknownBracket' }),
          messageInfo: expect.any(Object),
          message: `Not sent. The resting entry buy ${first.availableSize} at 59950 has no stop loss this app can read, so its risk cannot be measured. Cancel it.`,
        });
        expect(readEnforcedRiskBudget(reserved, LONG), name).toBeNull();
        // reducing orders never depend on it
        expect(decide(reserved, marketSell(60_000, 0.01, { reduceOnly: true })), name).toEqual({
          kind: 'allow',
          why: 'reducing',
        });
      }
      // a row that carries its stop needs no record, and a kept record prices the entry where it was sent
      const carried = reloaded(book({}));
      expect(
        readEnforcedRiskBudget(
          reloaded(
            enforcedRiskBook({
              plannedStops: { long: 59_900 },
              farthestBrackets: {},
              orders: [{ ...row, stopLoss: 58_000 }],
            }),
          ),
          LONG,
        )?.committedLoss,
      ).toBeCloseTo(used, 4);
      expect(readEnforcedRiskBudget(carried, LONG)).toBeNull();
      expect(readEnforcedRiskBudget(reloaded(book({ long: 58_000 })), LONG)?.committedLoss).toBe(Infinity);
    });

    it("review B B1: a row at an amend's terms, optimistic or not, never covers the old terms while it is pending", () => {
      const market = { ...LINEAR_BTCUSDT, takerFee: 0 };
      const stop = stopOrder(LONG, 58_000, 0, { id: 'stop' });
      const oldRow = limitEntry(LONG, 59_400, 0.033, { id: 'v1', clientOrderId: 'c1' });
      const book = (orders: Order[]) =>
        enforcedRiskBook({
          market,
          bufferBps: 0,
          maxLoss: { kind: 'amount', value: 1e9 },
          orders: [stop, ...orders],
          farthestBrackets: { long: 58_000 },
        });
      // the venue still holds 0.033 at 59,400 until it applies the amend
      const venueOld = 0.033 * (59_400 - 58_000);
      expect(venueOld).toBeCloseTo(46.2, 9);
      for (const [price, remaining] of [
        [58_100, 0.033],
        [59_000, 0.015],
      ]) {
        const resting = reserveRestingEntries(NO_RESERVATIONS, book([oldRow]), ACCOUNT, SYMBOL, {
          at: 1,
          hedged: false,
        });
        const amended = reserveAmend(resting, amendOf('a1', price, remaining, { clientOrderId: 'c1' }));
        const lossOf = (state: EnforcedRiskReservations, rows: Order[]) =>
          readEnforcedRiskBudget(withReservations(book(rows), state, ACCOUNT, SYMBOL), LONG)?.committedLoss ?? NaN;
        const atNew = { ...oldRow, price, amount: remaining, remaining };
        // the bug read 3.3 and 40.2
        for (const status of [OrderStatus.Updating, OrderStatus.Open]) {
          expect(lossOf(amended, [{ ...atNew, status }])).toBeGreaterThanOrEqual(venueOld - 1e-9);
        }
        // accepted, the row at the new terms is the order
        const accepted = acknowledgeSend(amended, 'a1', { readAfter: 2, accepted: true });
        expect(lossOf(accepted, [atNew])).toBeGreaterThanOrEqual(remaining * (price - 58_000) - 1e-9);
      }
    });

    it("review B B2: a confirmed resting reservation's amend counts what the row showed filled before it", () => {
      // another device's buy of 0.027 at 58,900 shows 0.005 filled; the store is flat
      const row = (filled: number, price = 58_900, remaining = 0.027 - filled) =>
        limitEntry(LONG, price, 0.027, { id: 'v1', remaining, filled });
      let state = reserveRestingEntries(NO_RESERVATIONS, enforcedRiskBook({ orders: [row(0.005)] }), ACCOUNT, SYMBOL, {
        at: 1,
        hedged: false,
      });
      // its 0.005 is heard and a read confirms it in the store
      state = recordFill(state, { ...fill('v1', 0.005, 2, 58_900), clientOrderId: undefined }, 0);
      state = applyVenueRead(
        state,
        ACCOUNT,
        SYMBOL,
        read(3, 0.005, [{ id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy }]),
      );
      expect(state.sends[0]).toMatchObject({ nativeSize: 0.027, absorbedNative: 0.005 });
      expect(state.sends[0]).not.toHaveProperty('filledUnconfirmed');
      // 0.006 more fills unheard; the row shows 0.011 filled, and the order is amended to 0.006 at 60,100
      const amended = reserveAmend(state, amendOf('a1', 60_100, 0.006, { nativeFilled: 0.011 }));
      // the venue: 0.005 in the store, 0.006 unheard and 0.006 resting (the bug counted 0.012)
      const reach = (s: EnforcedRiskReservations, orders: Order[]) => {
        const book = withReservations(
          enforcedRiskBook({ positions: [openPosition(LONG, 0.005, 58_900)], orders }),
          s,
          ACCOUNT,
          SYMBOL,
        );
        return (
          0.005 +
          book.orders
            .filter((o) => isWorkingOpeningOrder(o, OrderSide.Buy))
            .reduce((t, o) => t + book.nativeRemaining(o), 0) +
          counted(s, enforcedRiskBook({ orders }), OrderSide.Buy)
        );
      };
      const settled = [
        amended,
        acknowledgeSend(amended, 'a1', { readAfter: 4, accepted: true }),
        acknowledgeSend(amended, 'a1', { readAfter: 4 }),
      ];
      for (const s of settled) {
        for (const rows of [[], [row(0.011)], [row(0.011, 60_100, 0.006)]]) {
          expect(reach(s, rows)).toBeGreaterThanOrEqual(0.017 - 1e-12);
        }
      }
    });

    it("review B residual: a stale row's lots are priced at the worst terms they may have filled under", () => {
      const STOP = stopOrder(LONG, 59_000, 0, { id: 'stop' });
      const lossOf = (state: EnforcedRiskReservations, orders: Order[], positions: Position[] = []) =>
        readEnforcedRiskBudget(
          withReservations(
            enforcedRiskBook({ orders: [STOP, ...orders], positions, farthestBrackets: { long: 59_000 } }),
            state,
            ACCOUNT,
            SYMBOL,
          ),
          LONG,
        )?.committedLoss ?? NaN;
      // a buy of 0.05 at 59,900; the venue fills 0.03 there, unheard, and its row goes stale
      let state = reserveAll(send('c1', 0.05, { price: 59_900, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      // dragged toward the stop from the stale row, which shows nothing filled; accepted
      state = reserveAmend(state, amendOf('a1', 59_100, 0.05));
      state = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      // 0.01 fills at the new price and is heard; the row shows the new price and none of the fills
      state = recordFill(state, fill('v1', 0.01, 3, 59_100), 0);
      const stale = limitEntry(LONG, 59_100, 0.05, { id: 'v1', clientOrderId: 'c1' });
      // the venue: 0.03 filled at 59,900, 0.01 at 59,100 and 0.01 resting there
      const filled = [openPosition(LONG, 0.03, 59_900), openPosition(LONG, 0.01, 59_100, LINEAR_BTCUSDT, { id: 'b' })];
      const truth = lossOf(NO_RESERVATIONS, [limitEntry(LONG, 59_100, 0.01)], filled);
      expect(lossOf(state, [stale])).toBeGreaterThanOrEqual(truth - 1e-9);
      // a read issued after the answer: its positions hold every lot filled under the old terms
      const shown = applyVenueRead(
        state,
        ACCOUNT,
        SYMBOL,
        read(3, 0.04, [{ id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy }]),
      );
      expect(shown.sends[0]).not.toHaveProperty('priorFill');
      expect(lossOf(shown, [stale], filled)).toBeGreaterThanOrEqual(truth - 1e-9);
      expect(lossOf(shown, [stale], filled)).toBeLessThan(lossOf(state, [stale], filled));
      // a read issued before the answer proves nothing about the old terms
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(1, 0)).sends[0].priorFill).toEqual({
        price: 59_900,
        marketFilled: false,
      });
    });

    it("review B: an unsized close in flight takes the whole position's closing credit until its evidence releases it", () => {
      const book = enforcedRiskBook({
        positions: [openPosition(SHORT, 1, 60_000)],
        orders: [stopOrder(SHORT, 61_000)],
      });
      // a close path with no quantity (Binance's closePosition)
      expect(gate(NO_RESERVATIONS, book, marketBuy(60_000, 0, { closesPosition: true }), 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 0, reduceOnly: true, reserve: 'close' }],
      });
      let state = reserveSend(NO_RESERVATIONS, send('z1', 0, { closeOnly: true }));
      for (const mode of ['cap', 'refuse'] as const) {
        expect(gate(state, book, marketBuy(60_000, 1), mode)).toMatchObject({
          send: false,
          decision: { reason: 'noStop', reducingSize: 0 },
        });
      }
      // a fill of it absorbed releases nothing: it may still be closing
      state = acknowledgeSend(state, 'z1', { venueOrderIds: ['vz'], readAfter: 2 });
      state = recordFill(state, fill('vz', 0.4, 1), -1);
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: -0.6 });
      expect(held(state)).toEqual(['z1']);
      expect(gate(state, book, marketBuy(60_000, 1), 'refuse').send).toBe(false);
      // a read showing it gone does
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(2, -0.6))).toEqual(NO_RESERVATIONS);
    });

    it('review A N2: a reduce-only close reserved on a hedge leg never throws, so the close always goes', () => {
      expect(reserveSend(NO_RESERVATIONS, sell('h1', 1, { leg: 'long', closeOnly: true })).sends).toHaveLength(1);
      expect(() => reserveSend(NO_RESERVATIONS, sell('h2', 1, { leg: 'long' }))).toThrow(
        expect.objectContaining({ code: 'hedgeCloser' }),
      );
    });

    it('review A N1: float noise in the closing split never reads as a flip', () => {
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 0.25, 60_000)],
        orders: [stopOrder(LONG, 59_000)],
      });
      const state = reserveSend(NO_RESERVATIONS, sell('c1', 0.2, { closeOnly: true }));
      // 0.25 - 0.2 is 0.04999999999999999
      expect(0.25 - 0.2).toBeLessThan(0.05);
      for (const mode of ['cap', 'refuse'] as const) {
        expect(gate(state, book, marketSell(60_000, 0.05), mode)).toEqual({
          send: true,
          nativeSize: 0.05,
          capped: false,
          decision: { kind: 'allow', why: 'reducing' },
          sends: [{ nativeSize: 0.05, reduceOnly: true, reserve: 'close' }],
        });
      }
    });

    it('a market that takes no reduce-only market order gives a plain closer no credit; closes still pass', () => {
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 1, 60_000)],
        orders: [stopOrder(LONG, 59_000)],
        reduceOnlyMarket: false,
      });
      expect(gate(NO_RESERVATIONS, book, marketSell(60_000, 1), 'refuse')).toEqual({
        send: false,
        decision: expect.objectContaining({ kind: 'refuse', reason: 'noStop', reducingSize: 0, openingSize: 1 }),
        messageInfo: expect.any(Object),
        message:
          'Not sent: this market takes no reduce-only market order, so this order would open if anything else ' +
          'closes the position first. The trade has no stop loss. Closing the position goes through.',
      });
      // with a planned stop for the short it is all opening, priced as if from flat
      expect(
        gate(NO_RESERVATIONS, { ...book, plannedStops: { short: 61_000 } }, marketSell(60_000, 1), 'cap'),
      ).toMatchObject({
        send: true,
        nativeSize: 0.089,
        sends: [{ nativeSize: 0.089, reduceOnly: false, reserve: 'send', bracketStop: 61_000 }],
      });
      expect(gate(NO_RESERVATIONS, book, marketSell(60_000, 1, { closesPosition: true }), 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 1, reduceOnly: true, reserve: 'close' }],
      });
    });
  });

  describe('review round 12', () => {
    const gate = (
      state: EnforcedRiskReservations,
      book: EnforcedRiskBook,
      candidate: Parameters<typeof enforceOpeningRisk>[1],
      mode: 'cap' | 'refuse',
    ) => enforceOpeningRisk(withReservations(book, state, ACCOUNT, SYMBOL), candidate, mode);
    const STOP = stopOrder(LONG, 59_000, 0, { id: 'stop' });
    // these entries' stops are unknown: the record holds the planned stop alone (round 15)
    const RECORD = { long: 59_000 };
    const OPEN_V1 = { id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy };
    const longLoss = (state: EnforcedRiskReservations, orders: Order[] = [], positions: Position[] = []) =>
      readEnforcedRiskBudget(
        withReservations(
          enforcedRiskBook({ orders: [STOP, ...orders], positions, farthestBrackets: RECORD }),
          state,
          ACCOUNT,
          SYMBOL,
        ),
        LONG,
      )?.committedLoss ?? NaN;
    /** A buy of 0.05 at 59,900, acked as v1, whose drag to `price` is answered without `accepted`. */
    const timedOutDrag = (price: number) => {
      let state = reserveAll(send('c1', 0.05, { price: 59_900, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      state = reserveAmend(state, amendOf('a1', price, 0.05));
      return acknowledgeSend(state, 'a1', { readAfter: 2 });
    };
    // the venue may still hold 0.05 at 59,900, entry fee to pay
    const venueOld = (more: Order[] = []) => longLoss(NO_RESERVATIONS, [limitEntry(LONG, 59_900, 0.05), ...more]);

    it("review A B1: a read after an amend that was not accepted keeps the old terms' price", () => {
      const truth = venueOld();
      expect(truth).toBeCloseTo(49.45, 2);
      // a read issued after the answer shows the order live: it cannot say which terms it holds
      const state = applyVenueRead(timedOutDrag(59_100), ACCOUNT, SYMBOL, read(3, 0, [OPEN_V1]));
      expect(state.sends[0]).toMatchObject({
        priorFill: { price: 59_900, marketFilled: false },
        settledUnaccepted: true,
      });
      // it then fills at 59,900, unheard, and its row leaves before the store lands it (the bug read 9.43)
      expect(longLoss(state)).toBeGreaterThanOrEqual(truth - 1e-9);
      // a second buy at 59,900 fits only what is left (the bug admitted 0.091: 139.44 of 100)
      const second = decide(
        withReservations(enforcedRiskBook({ orders: [STOP], farthestBrackets: RECORD }), state, ACCOUNT, SYMBOL),
        limitBuy(59_900, 1),
      );
      const admitted = second.kind === 'cap' ? second.availableSize : second.kind === 'fits' ? 1 : 0;
      expect(venueOld([limitEntry(LONG, 59_900, admitted)])).toBeLessThanOrEqual(100 + 1e-9);
      // a stale row still at the unapplied terms counts them too
      for (const status of [OrderStatus.Open, OrderStatus.Updating]) {
        const row = limitEntry(LONG, 59_100, 0.05, { id: 'v1', clientOrderId: 'c1', status });
        expect(longLoss(state, [row])).toBeGreaterThanOrEqual(truth - 1e-9);
      }
      // a later accepted amend settles the order's terms: a read after its answer may drop the old price
      const accepted = acknowledgeSend(reserveAmend(state, amendOf('a2', 59_100, 0.05)), 'a2', {
        readAfter: 4,
        accepted: true,
      });
      expect(accepted.sends[0]).not.toHaveProperty('settledUnaccepted');
      expect(applyVenueRead(accepted, ACCOUNT, SYMBOL, read(4, 0, [OPEN_V1])).sends[0]).not.toHaveProperty('priorFill');
      // and a read showing it gone releases it, as before
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(3, 0.05))).toEqual(NO_RESERVATIONS);
    });

    it('review B B1: a second drag after a timed-out one never prices the old terms nowhere', () => {
      let state = applyVenueRead(timedOutDrag(59_100), ACCOUNT, SYMBOL, read(20, 0, [OPEN_V1]));
      // the trader drags again; the store row is the optimistic one at the new price
      state = reserveAmend(state, amendOf('a2', 59_500, 0.05));
      const optimistic = limitEntry(LONG, 59_500, 0.05, {
        id: 'v1',
        clientOrderId: 'c1',
        status: OrderStatus.Updating,
      });
      // the venue still holds 0.05 at 59,900 (the bug read 38.86)
      expect(longLoss(state, [optimistic])).toBeGreaterThanOrEqual(venueOld() - 1e-9);
      expect(longLoss(state)).toBeGreaterThanOrEqual(venueOld() - 1e-9);
    });

    it('review A B2: a trigger entry priced at an earlier fill is still walked from its own trigger', () => {
      const position = [openPosition(LONG, 0.01, 60_000)];
      const conditional = (trigger: number, limit: number) =>
        limitEntry(LONG, trigger, 0.01, {
          id: 'v1',
          clientOrderId: 'c1',
          type: OrderType.Conditional,
          extra: { conditionalOrderPrice: limit },
        });
      // a buy conditional at 59,600/59,500, amended past the stop to 58,500/58,400 and accepted
      let state = reserveAll(send('c1', 0.01, { price: 59_500, trigger: 59_600, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      state = reserveAmend(state, amendOf('a1', 58_400, 0.01, { trigger: 58_500 }));
      state = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      const book = (orders: Order[]) =>
        withReservations(
          enforcedRiskBook({ positions: position, orders: [STOP, ...orders], farthestBrackets: RECORD }),
          state,
          ACCOUNT,
          SYMBOL,
        );
      // without reservations the row alone triggers only after the stop has flattened the long
      const plain = enforcedRiskBook({
        positions: position,
        orders: [STOP, conditional(58_500, 58_400)],
        farthestBrackets: RECORD,
      });
      expect(readEnforcedRiskBudget(plain, LONG)?.entriesBeyondLastStop).toBe(1);
      // with the row showing the new terms or none, the earlier fill's price never moves its trigger
      // (the bug read 16.48 and capped a market buy at 0.074)
      for (const orders of [[conditional(58_500, 58_400)], []]) {
        expect(readEnforcedRiskBudget(book(orders), LONG)?.entriesBeyondLastStop).toBe(1);
        expect(decide(book(orders), marketBuy(60_000, 1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      }
      // within the stop it is walked from its own trigger and pays the earlier, worse fill
      const inside = reserveAmend(
        acknowledgeSend(reserveAmend(state, amendOf('a2', 59_100, 0.01, { trigger: 59_200 })), 'a2', {
          readAfter: 3,
          accepted: true,
        }),
        amendOf('a3', 59_100, 0.01, { trigger: 59_200 }),
      );
      const paid = enforcedRiskBook({
        positions: [...position, openPosition(LONG, 0.01, 59_500, LINEAR_BTCUSDT, { id: 'b' })],
        orders: [STOP],
        farthestBrackets: RECORD,
      });
      expect(
        readEnforcedRiskBudget(
          withReservations(
            enforcedRiskBook({ positions: position, orders: [STOP], farthestBrackets: RECORD }),
            inside,
            ACCOUNT,
            SYMBOL,
          ),
          LONG,
        )?.committedLoss,
      ).toBeGreaterThanOrEqual((readEnforcedRiskBudget(paid, LONG)?.committedLoss ?? NaN) - 1e-9);
    });

    it('after a drag back that was not accepted, a trigger past the stop may still be where the order rests', () => {
      const position = [openPosition(LONG, 0.01, 60_000)];
      // a buy conditional at 59,600/59,500 is dragged past the stop to 58,500/58,400, accepted
      let state = reserveAll(send('c1', 0.01, { price: 59_500, trigger: 59_600, marketFilled: false }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      state = reserveAmend(state, amendOf('a1', 58_400, 0.01, { trigger: 58_500 }));
      state = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      // dragged back inside the stop, the amend times out: the venue may still hold 58,500/58,400
      state = reserveAmend(state, amendOf('a2', 59_500, 0.01, { trigger: 59_600 }));
      state = acknowledgeSend(state, 'a2', { readAfter: 3 });
      expect(state.sends[0]).toMatchObject({ settledUnaccepted: true, olderRest: 58_400 });
      // its row leaves (a read issued after the answer changes nothing): it may trigger past the stop
      for (const s of [state, applyVenueRead(state, ACCOUNT, SYMBOL, read(4, 0.01, [OPEN_V1]))]) {
        const book = withReservations(
          enforcedRiskBook({ positions: position, orders: [STOP], farthestBrackets: RECORD }),
          s,
          ACCOUNT,
          SYMBOL,
        );
        expect(readEnforcedRiskBudget(book, LONG)?.entriesBeyondLastStop).toBe(1);
        expect(decide(book, marketBuy(60_000, 1))).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
      }
      // an accepted drag back settles it inside the stop
      const back = acknowledgeSend(reserveAmend(state, amendOf('a3', 59_500, 0.01, { trigger: 59_600 })), 'a3', {
        readAfter: 5,
        accepted: true,
      });
      expect(back.sends[0]).not.toHaveProperty('olderRest');
      const settled = withReservations(
        enforcedRiskBook({ positions: position, orders: [STOP], farthestBrackets: RECORD }),
        back,
        ACCOUNT,
        SYMBOL,
      );
      expect(readEnforcedRiskBudget(settled, LONG)?.entriesBeyondLastStop).toBe(0);
    });

    it("an unsized close's possible move keeps another send's fill from being absorbed by guess", () => {
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 0.04, 60_000)],
        orders: [STOP],
        plannedStops: { short: 61_000 },
      });
      // a close with no quantity goes out, then a plain sell: all of it opens, priced at the short's bracket
      expect(gate(NO_RESERVATIONS, book, marketSell(60_000, 0, { closesPosition: true }), 'cap')).toMatchObject({
        sends: [{ nativeSize: 0, reduceOnly: true, reserve: 'close' }],
      });
      let state = reserveSend(NO_RESERVATIONS, sell('z1', 0, { closeOnly: true }));
      expect(gate(state, book, marketSell(60_000, 0.04), 'cap')).toMatchObject({
        sends: [{ nativeSize: 0.04, reduceOnly: false, reserve: 'send', bracketStop: 61_000 }],
      });
      state = reserveSend(state, sell('c1', 0.04, { bracketStop: 61_000 }));
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 2 });
      // the close flattens the long, its event lost; the sell then opens a short, heard while the store is long
      state = recordFill(state, fill('v1', 0.04, 3, 59_990, OrderSide.Sell), 0.04);
      // the store lands only the close: the move may be the close's alone, so the sell is not credited
      state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
      expect(held(state)).toEqual(['z1', 'c1']);
      // the next sell fits only what the short left (the bug released c1 and admitted 110.4 of 100)
      const flat = enforcedRiskBook({ orders: [STOP], plannedStops: { short: 61_000 } });
      const next = gate(state, flat, marketSell(60_000, 1), 'cap');
      const admitted = next.send ? next.nativeSize : 0;
      const shortLoss = readEnforcedRiskBudget(
        enforcedRiskBook({
          positions: [openPosition(SHORT, 0.04, 59_990)],
          orders: [stopOrder(SHORT, 61_000)],
          farthestBrackets: { short: 61_000 },
          extraEntries: [{ side: OrderSide.Sell, price: 60_000, nativeSize: admitted, marketFilled: true }],
        }),
        SHORT,
      )?.committedLoss;
      expect(shortLoss).toBeLessThanOrEqual(100 + 1e-9);
      // the close's own evidence releases it, and the frame then credits the sell
      state = acknowledgeSend(state, 'z1', { venueOrderIds: ['vz'], readAfter: 4 });
      expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(5, -0.04))).toEqual(NO_RESERVATIONS);
      // a Clear of the close blinds the leg instead: the frame holding only the close still credits nothing
      const cleared = clearReservation(state, 'z1', 6);
      expect(held(cleared)).toEqual(['c1']);
      expect(absorbFills(cleared, ACCOUNT, SYMBOL, { net: 0 })).toBe(cleared);
      expect(applyVenueRead(cleared, ACCOUNT, SYMBOL, read(6, -0.04))).toEqual(NO_RESERVATIONS);
    });

    it('a resting reservation is scoped to its account and symbol, whatever venue id it shares', () => {
      const row = limitEntry(LONG, 59_900, 0.05, { id: '42' });
      const rows = enforcedRiskBook({ orders: [row] });
      let state = reserveRestingEntries(NO_RESERVATIONS, rows, 'other', SYMBOL, { at: 1, hedged: false });
      state = reserveRestingEntries(state, rows, ACCOUNT, 'ETHUSDT', { at: 1, hedged: false });
      state = reserveRestingEntries(state, rows, ACCOUNT, SYMBOL, { at: 1, hedged: false });
      expect(new Set(held(state)).size).toBe(3);
      expect(state.sends.map((r) => r.venueOrderIds)).toEqual([['42'], ['42'], ['42']]);
      expect(held(state)).toContain(restingId('42'));
      // its row leaves before its fill is heard: this trade's gate still counts it
      expect(counted(state)).toBeCloseTo(0.05, 12);
      // and its own evidence releases only it
      const gone = applyVenueRead(
        acknowledgeSend(state, restingId('42'), { readAfter: 2 }),
        ACCOUNT,
        SYMBOL,
        read(2, 0.05),
      );
      expect(gone.sends.map((r) => [r.account, r.symbol])).toEqual([
        ['other', SYMBOL],
        [ACCOUNT, 'ETHUSDT'],
      ]);
    });

    it('flat with no planned stop, entries price at their known brackets and an order needs its own stop', () => {
      const book = (orders: Order[] = [], farthestBrackets: EnforcedRiskBook['farthestBrackets'] = {}) =>
        enforcedRiskBook({ orders, farthestBrackets });
      const first = gate(NO_RESERVATIONS, book(), limitBuy(59_900, 0.05, { attachedStop: 59_000 }), 'cap');
      expect(first).toMatchObject({ send: true, sends: [{ nativeSize: 0.05, reserve: 'send', bracketStop: 59_000 }] });
      const state = reserveSend(
        NO_RESERVATIONS,
        send('c1', 0.05, { price: 59_900, marketFilled: false, bracketStop: 59_000 }),
      );
      const used = venueOld();
      for (const orders of [[], [limitEntry(LONG, 59_900, 0.05, { clientOrderId: 'c1' })]]) {
        const reserved = withReservations(book(orders), state, ACCOUNT, SYMBOL);
        expect(readEnforcedRiskBudget(reserved, LONG)?.committedLoss).toBeCloseTo(used, 4);
        // a second buy with its own stop fits what is left (it was refused: the trade read as unstopped)
        const second = decide(reserved, limitBuy(59_900, 1, { attachedStop: 59_000 }));
        expect(second.kind).toBe('cap');
        const admitted = second.kind === 'cap' ? second.availableSize : 0;
        expect(admitted).toBeGreaterThan(0);
        expect(venueOld([limitEntry(LONG, 59_900, admitted)])).toBeLessThanOrEqual(100 + 1e-9);
        // one riding no stop has none
        expect(decide(reserved, limitBuy(59_900, 1))).toMatchObject({ kind: 'refuse', reason: 'noStop' });
      }
      // an entry with neither a readable bracket nor a record still refuses; with a record it prices there
      const unknown = limitEntry(LONG, 59_800, 0.01, { id: 'x' });
      expect(
        decide(
          withReservations(book([unknown]), state, ACCOUNT, SYMBOL),
          limitBuy(59_900, 1, { attachedStop: 59_000 }),
        ),
      ).toMatchObject({ kind: 'refuse', reason: 'unknownBracket' });
      const recorded = withReservations(book([unknown], { long: 58_000 }), state, ACCOUNT, SYMBOL);
      expect(readEnforcedRiskBudget(recorded, LONG)?.committedLoss).toBeGreaterThan(used + 0.01 * (59_800 - 58_000));
    });
  });

  it("lead: a second send inside an amend's cancel-and-replace gap never takes committed loss past the max loss", () => {
    // A resting buy, held by its send or by a resting reservation (from the first gate or the amend's own), is
    // amended up or down in price and size. Before the amend it may have filled part at its old price, shown in
    // its row but unheard, in the store or not. The amend is in flight, accepted or timed out, and a venue read
    // issued after the answer may show the order live. Its row is gone (the cancel-and-replace gap), still at the
    // old terms, or at the new. A second opening send is then gated in cap mode and reserved. In every venue state
    // that book allows, committed loss stays within the max loss.
    const RUNS = 6_000;
    const STOP = stopOrder(LONG, 59_000, 0, { id: 'stop' });
    const stats = { admitted: 0, lowering: 0, adding: 0, gap: 0, filledOld: 0, readAfterTimeout: 0 };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(700_000 + run);
      const pick = (n: number) => Math.floor(random() * n);
      const position = pick(3) * 0.01;
      const old = { price: 59_100 + pick(890), size: (1 + pick(40)) * 0.001 };
      const next = { price: 59_100 + pick(890), size: (1 + pick(40)) * 0.001 };
      const filled = random() < 0.5 ? pick(Math.round(old.size / 0.001)) * 0.001 : 0;
      const inStore = random() < 0.5;
      // a read issued after the answer: the positions read after it, now in the store, hold the earlier fills
      const readAfterAnswer = random() < 0.4;
      if (filled > 0) stats.filledOld++;
      // sends ride the stop (bracket null); a resting reservation's stop is unknown, priced at the record (round 15)
      const book = (orders: Order[], extraEntries: EnforcedRiskWorkingEntry[] = [], held = position) =>
        enforcedRiskBook({
          positions: held > 0 ? [openPosition(LONG, held, 60_000)] : [],
          orders: [STOP, ...orders],
          extraEntries,
          farthestBrackets: { long: 59_000 },
        });
      const store = position + (inStore || readAfterAnswer ? filled : 0);
      const oldRow = limitEntry(LONG, old.price, old.size, {
        id: 'v1',
        clientOrderId: 'c1',
        remaining: old.size - filled,
        filled,
      });
      const newRow = limitEntry(LONG, next.price, filled + next.size, {
        id: 'v1',
        clientOrderId: 'c1',
        remaining: next.size,
        filled,
      });
      const holder = pick(3);
      let state = NO_RESERVATIONS;
      if (holder === 0) {
        state = reserveSend(state, send('c1', old.size, { price: old.price, marketFilled: false, bracketStop: null }));
        state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      } else {
        // reserved at the first gate, or at the amend's own gate when the order appeared since
        state = reserveRestingEntries(state, book([oldRow], [], store), ACCOUNT, SYMBOL, {
          at: holder,
          hedged: false,
        });
      }
      state = reserveAmend(state, amendOf('a1', next.price, next.size, { clientOrderId: 'c1', nativeFilled: filled }));
      const answer = pick(3);
      if (answer === 1) state = acknowledgeSend(state, 'a1', { readAfter: 3, accepted: true });
      if (answer === 2) state = acknowledgeSend(state, 'a1', { readAfter: 3 });
      if (answer !== 0 && readAfterAnswer) {
        state = applyVenueRead(state, ACCOUNT, SYMBOL, {
          issuedAt: 4,
          orders: [{ id: 'v1', clientOrderId: 'c1', status: OrderStatus.Open, side: OrderSide.Buy }],
          positions: { net: store },
        });
        if (answer === 2) stats.readAfterTimeout++;
      }
      const shown = pick(3);
      const rows = shown === 0 ? [] : [shown === 1 ? oldRow : newRow];
      const outcome = enforceOpeningRisk(
        withReservations(book(rows, [], store), state, ACCOUNT, SYMBOL),
        marketBuy(60_000, 1),
        'cap',
      );
      if (!outcome.send) continue;
      stats.admitted++;
      if (shown === 0) stats.gap++;
      const restingLoss = (terms: typeof old) =>
        readEnforcedRiskBudget(book([limitEntry(LONG, terms.price, terms.size)]), LONG)?.committedLoss ?? NaN;
      if (restingLoss(next) < restingLoss(old)) stats.lowering++;
      else stats.adding++;
      // reserved, the gate's own book stays within the max loss
      const second = reserveSend(state, send('c2', outcome.nativeSize, { bracketStop: outcome.sends[0].bracketStop }));
      const counted = readEnforcedRiskBudget(withReservations(book(rows, [], store), second, ACCOUNT, SYMBOL), LONG);
      // The venue's answer, not the row, says which terms may be live: an amend pending or not accepted may never
      // have applied, whether its row shows the old terms or none. After a timeout the host has reverted any
      // optimistic row (a host premise), so a row then at the new terms is the venue's own.
      const venueStates = answer === 1 || (answer === 2 && shown === 2) ? [next] : [old, next];
      for (const terms of venueStates) {
        const remaining = terms === old ? old.size - filled : next.size;
        const truth = readEnforcedRiskBudget(
          enforcedRiskBook({
            positions: [
              ...(position > 0 ? [openPosition(LONG, position, 60_000)] : []),
              // what it filled before the amend is in the venue's position at the old price, its fee paid
              ...(filled > 0 ? [openPosition(LONG, filled, old.price, LINEAR_BTCUSDT, { id: 'filled' })] : []),
            ],
            orders: [STOP],
            extraEntries: [
              { side: OrderSide.Buy, price: terms.price, nativeSize: remaining, marketFilled: false, stop: null },
              { side: OrderSide.Buy, price: 60_000, nativeSize: outcome.nativeSize, marketFilled: true, stop: null },
            ],
          }),
          LONG,
        );
        if (
          !counted ||
          !truth ||
          truth.committedLoss > truth.maxLoss * (1 + 1e-9) ||
          counted.committedLoss > counted.maxLoss * (1 + 1e-9)
        ) {
          throw new Error(
            `run ${run}: ${JSON.stringify({ position, old, next, filled, inStore, holder, answer, shown, outcome, counted, truth })}`,
          );
        }
      }
    }
    expect(stats.admitted).toBeGreaterThan(RUNS / 4);
    expect(stats.lowering).toBeGreaterThan(RUNS / 10);
    expect(stats.adding).toBeGreaterThan(RUNS / 10);
    expect(stats.gap).toBeGreaterThan(RUNS / 20);
    expect(stats.filledOld).toBeGreaterThan(RUNS / 4);
    expect(stats.readAfterTimeout).toBeGreaterThan(RUNS / 20);
  }, 120_000);

  it('CodeRabbit: a reservation of any positive size counts until its own evidence releases it', () => {
    const tiny = 1e-10;
    let state = reserveAll(send('c1', tiny));
    expect(counted(state)).toBe(tiny);
    // answered but still open at the venue, with a position that never moved: still held
    state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
    const open = { id: 'v1', status: OrderStatus.Open, side: OrderSide.Buy };
    expect(applyVenueRead(state, ACCOUNT, SYMBOL, read(1, 0, [open]))).toEqual(state);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: 0 })).toBe(state);
    // its own fill releases it once the position holds it
    state = recordFill(state, fill('v1', tiny, 2), 0);
    expect(counted(state)).toBe(tiny);
    expect(absorbFills(state, ACCOUNT, SYMBOL, { net: tiny })).toEqual(NO_RESERVATIONS);
    // half filled: the other half still counts
    let half = recordFill(reserveAll(send('c2', 2 * tiny)), fill('c2', tiny, 1), 0);
    half = absorbFills(half, ACCOUNT, SYMBOL, { net: 2 * tiny });
    expect(held(half)).toEqual(['c2']);
    expect(counted(half)).toBeCloseTo(tiny, 20);
  });

  it('TEAL-504: an unanswered amend counts both sets of terms, and the venue floor holds its order at one', () => {
    // a buy for 0.05 resting at 59,500, amended to 59,800 and unanswered: the venue holds one of the two. The gate
    // counts both; the floor walks the terms the row shows, or the first without a row, never both at once
    let state = reserveSend(
      NO_RESERVATIONS,
      send('c1', 0.05, { price: 59_500, marketFilled: false, bracketStop: 59_000 }),
    );
    state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
    state = reserveAmend(state, amendOf('a1', 59_800, 0.05, { bracketStop: 59_000 }));
    const book = (orders: Order[]) =>
      enforcedRiskBook({
        maxLoss: { kind: 'amount', value: 500 },
        positions: [openPosition(PositionSide.Long, 0.1, 60_000)],
        orders: [stopOrder(PositionSide.Long, 59_000, 0, { id: 'stop' }), ...orders],
        farthestBrackets: { long: 59_000 },
      });
    const row = limitEntry(PositionSide.Long, 59_500, 0.05, { id: 'v1', stopLoss: 59_000 });
    const alone = (price: number) =>
      readEnforcedRiskVenueFloor(
        book([limitEntry(PositionSide.Long, price, 0.05, { id: 'v1', stopLoss: 59_000 })]),
        PositionSide.Long,
      ) as number;
    // the row shows the old terms: the amend's layer is the other terms
    const shown = withReservations(book([row]), state, ACCOUNT, SYMBOL);
    expect(shown.extraEntries).toEqual([expect.objectContaining({ price: 59_800, alternateTerms: true })]);
    expect(readEnforcedRiskVenueFloor(shown, PositionSide.Long)).toBeCloseTo(alone(59_500), 9);
    // no row: both layers, the amend's the other terms
    const unshown = withReservations(book([]), state, ACCOUNT, SYMBOL);
    expect(unshown.extraEntries).toEqual([
      expect.not.objectContaining({ alternateTerms: true }),
      expect.objectContaining({ price: 59_800, alternateTerms: true }),
    ]);
    expect(readEnforcedRiskVenueFloor(unshown, PositionSide.Long)).toBeCloseTo(alone(59_500), 9);
    // the count walks both
    expect(readEnforcedRiskBudget(unshown, PositionSide.Long)?.committedLoss).toBeGreaterThan(
      Math.max(alone(59_500), alone(59_800)),
    );
  });

  describe('review round 13', () => {
    const BUFFER = 0.0005;
    /** One lot's loss at a stop, linear, fee 0.05% and buffer 5 bps; a stop through the fill exits there. */
    const longLoss = (fill: number, size: number, stop: number) => {
      const exit = Math.min(stop, fill) * (1 - BUFFER);
      return size * (fill - exit) + BUFFER * size * (fill + exit);
    };
    const shortLoss = (fill: number, size: number, stop: number) => {
      const exit = Math.max(stop, fill) * (1 + BUFFER);
      return size * (exit - fill) + BUFFER * size * (fill + exit);
    };
    const admitted = (decision: ReturnType<typeof decide>, requested: number) =>
      decision.kind === 'cap' ? decision.availableSize : decision.kind === 'fits' ? requested : 0;

    it('review A B1: a whole-position stop from a wide resting entry never takes a tight market add past the max loss', () => {
      // flat, no planned stop: a resting buy of 0.05 @ 59,900 with a 59,000 stop, then a market buy with 59,800
      const resting = limitEntry(LONG, 59_900, 0.05, { id: 'v1', stopLoss: 59_000 });
      const books = {
        'its row': enforcedRiskBook({ orders: [resting] }),
        'its reservation': withReservations(
          enforcedRiskBook(),
          reserveSend(NO_RESERVATIONS, send('c1', 0.05, { price: 59_900, marketFilled: false, bracketStop: 59_000 })),
          ACCOUNT,
          SYMBOL,
        ),
      };
      for (const [name, book] of Object.entries(books)) {
        const size = admitted(decide(book, marketBuy(60_000, 1, { attachedStop: 59_800 })), 1);
        // it used to cap at 0.158, for 220 against 100 once the resting entry fills last and its stop covers both
        expect(size, name).toBe(0.045);
        const wholePosition = longLoss(59_900, 0.05, 59_000) + longLoss(60_000 * (1 + BUFFER), size, 59_000);
        expect(wholePosition, name).toBeLessThanOrEqual(100);
        expect(wholePosition + longLoss(60_000 * (1 + BUFFER), 0.001, 59_000), name).toBeGreaterThan(100);
      }
    });

    it('review A B1: the same on the planned-stop path, and for a short', () => {
      // planned 59,800, the candidate rides it; the resting entry was sent with 59,000
      const planned = enforcedRiskBook({
        plannedStops: { long: 59_800 },
        farthestBrackets: { long: 59_000 },
        orders: [limitEntry(LONG, 59_900, 0.05, { id: 'v1', stopLoss: 59_000 })],
      });
      const outcome = enforceOpeningRisk(planned, marketBuy(60_000, 1), 'cap');
      expect(outcome).toMatchObject({ send: true, sends: [{ bracketStop: 59_800 }] });
      const size = outcome.send ? outcome.nativeSize : 0;
      expect(size).toBe(0.045);
      expect(longLoss(59_900, 0.05, 59_000) + longLoss(60_030, size, 59_000)).toBeLessThanOrEqual(100);
      // the mirror: a resting sell of 0.05 @ 60,100 with a 61,000 stop, then a market sell with 60,200
      const short = enforcedRiskBook({ orders: [limitEntry(SHORT, 60_100, 0.05, { id: 'v2', stopLoss: 61_000 })] });
      const sold = admitted(decide(short, marketSell(60_000, 1, { attachedStop: 60_200 })), 1);
      expect(sold).toBeGreaterThan(0);
      const truth = shortLoss(60_100, 0.05, 61_000) + shortLoss(60_000 * (1 - BUFFER), sold, 61_000);
      expect(truth).toBeLessThanOrEqual(100);
      expect(truth + shortLoss(60_000 * (1 - BUFFER), 0.001, 61_000)).toBeGreaterThan(100);
    });

    it('review B N2: an admitted order reads on the next book exactly as the gate priced it', () => {
      // planned 61,400 and an attached 61,300: the gate prices the sell at the farther, as its reservation reads
      const book = enforcedRiskBook({ plannedStops: { short: 61_400 } });
      const outcome = enforceOpeningRisk(book, marketSell(60_000, 1, { attachedStop: 61_300 }), 'cap');
      if (!outcome.send) throw new Error('expected a send');
      expect(outcome.sends).toMatchObject([{ bracketStop: 61_300 }]);
      const size = outcome.nativeSize;
      const priced = decide(book, marketSell(60_000, size, { attachedStop: 61_300 }));
      if (priced.kind !== 'fits') throw new Error(`expected fits, got ${priced.kind}`);
      const state = reserveSend(NO_RESERVATIONS, sell('c1', size, { bracketStop: 61_300 }));
      const next = readEnforcedRiskBudget(withReservations(book, state, ACCOUNT, SYMBOL), SHORT);
      expect(next?.committedLoss).toBeCloseTo(priced.committedLoss, 9);
      expect(next?.overBy).toBe(0);
      expect(next?.committedLoss).toBeCloseTo(shortLoss(60_000 * (1 - BUFFER), size, 61_400), 4);
    });

    it('review B N3: a farther admitted bracket leaves a known row where admission priced it', () => {
      const knownRow = limitEntry(LONG, 59_900, 0.02, { id: 'x', stopLoss: 59_200 });
      const book = (farthest: number) =>
        enforcedRiskBook({
          plannedStops: { long: 59_500 },
          farthestBrackets: { long: farthest },
          orders: [knownRow],
        });
      const outcome = enforceOpeningRisk(book(59_200), limitBuy(59_950, 1, { attachedStop: 58_800 }), 'cap');
      if (!outcome.send) throw new Error('expected a send');
      const size = outcome.nativeSize;
      const state = reserveSend(
        NO_RESERVATIONS,
        send('c1', size, { price: 59_950, marketFilled: false, bracketStop: 58_800 }),
      );
      // the new entry carries 58,800: the known row prices there too, as admission already priced it
      const next = readEnforcedRiskBudget(withReservations(book(58_800), state, ACCOUNT, SYMBOL), LONG);
      expect(next?.overBy).toBe(0);
      expect(next?.committedLoss).toBeCloseTo(longLoss(59_900, 0.02, 58_800) + longLoss(59_950, size, 58_800), 4);
      expect(next?.committedLoss).toBeGreaterThan(99);
    });

    it('review B N4: flat with no planned stop, an unknown bracket with no record says so', () => {
      const unknownRow = limitEntry(LONG, 59_800, 0.01, { id: 'x' });
      expect(
        decide(enforcedRiskBook({ orders: [unknownRow] }), limitBuy(59_900, 1, { attachedStop: 59_000 })),
      ).toMatchObject({
        kind: 'refuse',
        reason: 'unknownBracket',
      });
      // with a record and no planned stop, the unread entry may carry none: with the candidate cancelled nothing closes
      // it (CodeRabbit r4869130293, round 3b), so the book is unbounded and names it
      const recorded = enforcedRiskBook({ orders: [unknownRow], farthestBrackets: { long: 58_000 } });
      const named = { orderId: 'x', side: OrderSide.Buy, price: 59_800, nativeSize: 0.01 };
      expect(decide(recorded, limitBuy(59_900, 1, { attachedStop: 59_000 }))).toMatchObject({
        kind: 'refuse',
        reason: 'beyondLastStop',
        unknownBracketEntries: [named],
      });
      // riding no stop it still has none
      expect(decide(recorded, limitBuy(59_900, 1))).toMatchObject({ reason: 'noStop' });
      // A current plan does not prove the existing row was sent with a bracket (TEAL-540).
      const planned = { ...recorded, plannedStops: { long: 59_000 } };
      expect(decide(planned, limitBuy(59_900, 1, { attachedStop: 59_000 }))).toMatchObject({
        kind: 'refuse',
        reason: 'beyondLastStop',
        unknownBracketEntries: [named],
      });
    });

    it('review B N1: unaccepted amends over market-at-once older terms refuse neither side', () => {
      for (const side of [OrderSide.Buy, OrderSide.Sell]) {
        const long = side === OrderSide.Buy;
        let state = reserveSend(
          NO_RESERVATIONS,
          send('c1', 0.01, { side, bracketStop: long ? 59_000 : 61_000, clientIds: ['c1'] }),
        );
        state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
        state = reserveAmend(state, amendOf('a1', long ? 59_500 : 60_500, 0.01, { side }));
        state = acknowledgeSend(state, 'a1', { readAfter: 2 });
        const sent = state.sends[0];
        expect(sent.olderRest, side).toBe(long ? Infinity : -Infinity);
        const book = enforcedRiskBook({ plannedStops: long ? { long: 59_000 } : { short: 61_000 } });
        const candidate = long ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001);
        expect(decide(withReservations(book, state, ACCOUNT, SYMBOL), candidate).kind, side).toBe('fits');
      }
    });

    it("review A N4: an amend that moves or removes a resting entry's attached stop prices at the farther, or at no bound", () => {
      const row = (stopLoss?: number) =>
        limitEntry(LONG, 59_900, 0.05, { id: 'v1', clientOrderId: 'c1', ...(stopLoss ? { stopLoss } : {}) });
      const flat = (stopLoss?: number) =>
        enforcedRiskBook({ orders: [row(stopLoss)], farthestBrackets: { long: 59_000 } });
      let state = reserveRestingEntries(NO_RESERVATIONS, flat(59_500), ACCOUNT, SYMBOL, { at: 1, hedged: false });
      const loss = (stopLoss: number | undefined, at = state) =>
        readEnforcedRiskBudget(withReservations(flat(stopLoss), at, ACCOUNT, SYMBOL), LONG)?.committedLoss;
      const atBracket = (stop: number) => longLoss(59_900, 0.05, stop);
      expect(loss(59_500)).toBeCloseTo(atBracket(59_500), 5);
      // the row alone showing a farther stop (an amend that skipped the ledger) prices there
      expect(loss(59_200)).toBeCloseTo(atBracket(59_200), 5);
      // moved nearer: the row shows 59,800, the old 59,500 still counts, answered or not
      state = reserveAmend(state, amendOf('a1', 59_900, 0.05, { bracketStop: 59_800 }));
      expect(loss(59_800)).toBeCloseTo(atBracket(59_500), 5);
      state = acknowledgeSend(state, 'a1', { readAfter: 2, accepted: true });
      expect(loss(59_800)).toBeCloseTo(atBracket(59_500), 5);
      expect(loss(undefined)).toBeCloseTo(atBracket(59_500), 5);
      // moved farther: priced there while pending, whatever the row shows; a refusal reverts it
      const farther = reserveAmend(state, amendOf('a2', 59_900, 0.05, { bracketStop: 59_100 }));
      expect(loss(59_800, farther)).toBeCloseTo(atBracket(59_100), 5);
      expect(loss(59_800, releaseNotSent(farther, 'a2'))).toBeCloseTo(atBracket(59_500), 5);
      expect(loss(59_800, acknowledgeSend(farther, 'a2', { readAfter: 3 }))).toBeCloseTo(atBracket(59_100), 5);
      // removed: the entry may have no stop, so the side has no bound and every opening refuses
      const removed = reserveAmend(state, amendOf('a3', 59_900, 0.05, { bracketStop: null }));
      for (const at of [removed, acknowledgeSend(removed, 'a3', { readAfter: 3, accepted: true })]) {
        const budget = readEnforcedRiskBudget(withReservations(flat(59_800), at, ACCOUNT, SYMBOL), LONG);
        expect(budget?.committedLoss).toBe(Infinity);
        expect(budget?.entriesBeyondLastStop).toBe(1);
        expect(
          decide(
            withReservations(flat(59_800), at, ACCOUNT, SYMBOL),
            marketBuy(60_000, 0.001, { attachedStop: 59_800 }),
          ),
        ).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
        // reducing still passes
        expect(
          decide(withReservations(flat(59_800), at, ACCOUNT, SYMBOL), marketSell(60_000, 1, { reduceOnly: true })),
        ).toMatchObject({
          kind: 'allow',
        });
      }
      expect(loss(59_800, releaseNotSent(removed, 'a3'))).toBeCloseTo(atBracket(59_500), 5);
      // Reserved from a row with no readable stop: a pending alternative does not prove the old terms had one.
      const planned = enforcedRiskBook({
        orders: [row()],
        plannedStops: { long: 59_800 },
        farthestBrackets: { long: 59_000 },
      });
      const unknown = reserveAmend(
        reserveRestingEntries(NO_RESERVATIONS, planned, ACCOUNT, SYMBOL, { at: 1, hedged: false }),
        amendOf('a4', 59_900, 0.05, { bracketStop: 59_800 }),
      );
      for (const at of [unknown, acknowledgeSend(unknown, 'a4', { readAfter: 2, accepted: true })]) {
        // The row's new price does not establish protection on the older layer.
        const budget = readEnforcedRiskBudget(withReservations(planned, at, ACCOUNT, SYMBOL), LONG);
        expect(budget?.committedLoss).toBe(Infinity);
      }
    });

    it('decideEntryStopAmend: closer passes where it strands no entry; farther only within the max loss; a removal never', () => {
      const book = (state: EnforcedRiskReservations, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        withReservations(enforcedRiskBook({ farthestBrackets: { long: 59_000 }, ...extra }), state, ACCOUNT, SYMBOL);
      const base = reserveSend(
        NO_RESERVATIONS,
        send('c1', 0.04, { price: 59_900, marketFilled: false, bracketStop: 59_500 }),
      );
      // while pending, the amend counts beside the terms under it (the accepted brief double count)
      const amended = (bracketStop: number | null) =>
        reserveAmend(
          acknowledgeSend(base, 'c1', { venueOrderIds: ['v1'], readAfter: 1 }),
          amendOf('a1', 59_900, 0.04, { bracketStop }),
        );
      const decideAmend = (toStop: number | null, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        decideEntryStopAmend(book(base, extra), book(amended(toStop), extra), LONG, { fromStop: 59_500, toStop });
      expect(decideAmend(59_800)).toEqual({ kind: 'allow' });
      expect(decideAmend(59_000)).toEqual({ kind: 'allow' });
      expect(decideAmend(58_000)).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
      // round 16: without a stop of its own, the entry could fill once a take profit or close has flattened the trade
      expect(decideAmend(null)).toEqual({
        kind: 'refuse',
        reason: 'removesEntryStop',
        maxLossPrice: null,
        messageInfo: expect.any(Object),
        message:
          "Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. Move it closer.",
      });
      expect(decideAmend(null, { ...{ maxLoss: { kind: 'amount' as const, value: 10_000 } } })).toMatchObject({
        reason: 'removesEntryStop',
      });
      // over-risked, nothing farther passes, even one that adds nothing the record does not already count
      const over = { orders: [limitEntry(LONG, 59_900, 0.1, { id: 'x' })], farthestBrackets: { long: 58_000 } };
      expect(decideAmend(58_500, over)).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
      // TEAL-485: closer is modelled too, since its bracket may close the trade before another entry fills, so a data
      // gap refuses it; cancelling the entry still goes through
      expect(decideAmend(59_800, { positionsLoaded: false })).toEqual({
        kind: 'refuse',
        reason: 'unknownSize',
        maxLossPrice: null,
        messageInfo: expect.any(Object),
        message: "Entry's stop loss not moved. Positions have not loaded. Retry when they have.",
      });
      expect(decideAmend(58_000, { positionsLoaded: false })).toMatchObject({ kind: 'refuse', reason: 'unknownSize' });
    });
  });

  describe('review round 14: open, the whole position prices at the farthest bracket', () => {
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const wideMax = { maxLoss: { kind: 'amount' as const, value: 10_000 } };
    /** A held lot's loss at a stop (its entry fee is already paid), linear, fee 0.05% and buffer 5 bps. */
    const heldLong = (entry: number, size: number, stop: number) => {
      const exit = stop * (1 - BUFFER);
      return size * (entry - exit) + FEE * size * exit;
    };
    const heldShort = (entry: number, size: number, stop: number) => {
      const exit = stop * (1 + BUFFER);
      return size * (exit - entry) + FEE * size * exit;
    };
    /** A lot added at `fill`, both fees paid; a stop through the fill exits there. */
    const addedLong = (fill: number, size: number, stop: number) => {
      const exit = Math.min(stop, fill) * (1 - BUFFER);
      return size * (fill - exit) + FEE * size * (fill + exit);
    };
    const addedShort = (fill: number, size: number, stop: number) => {
      const exit = Math.max(stop, fill) * (1 + BUFFER);
      return size * (exit - fill) + FEE * size * (fill + exit);
    };
    const MARKET_BUY = 60_000 * (1 + BUFFER);
    const MARKET_SELL = 60_000 * (1 - BUFFER);
    const longBook = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
      enforcedRiskBook({
        positions: [openPosition(LONG, 0.1, 60_000)],
        orders: [stopOrder(LONG, 59_800, 0, { id: 'stop' }), ...(extra.orders ?? [])],
        ...Object.fromEntries(Object.entries(extra).filter(([key]) => key !== 'orders')),
      });
    const shortBook = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
      enforcedRiskBook({
        positions: [openPosition(SHORT, 0.1, 60_000)],
        orders: [stopOrder(SHORT, 60_200, 0, { id: 'stop' }), ...(extra.orders ?? [])],
        ...Object.fromEntries(Object.entries(extra).filter(([key]) => key !== 'orders')),
      });
    const committed = (decision: ReturnType<typeof decide>) => {
      if (decision.kind !== 'fits') throw new Error(`expected fits, got ${JSON.stringify(decision)}`);
      return decision.committedLoss;
    };

    it('lead repro: a position stopped at 59,800 and an add with an attached 59,000 count the whole position there', () => {
      const add = marketBuy(60_000, 0.1, { attachedStop: 59_000 });
      const perOrder = heldLong(60_000, 0.1, 59_800) + addedLong(MARKET_BUY, 0.1, 59_000);
      const whole = heldLong(60_000, 0.1, 59_000) + addedLong(MARKET_BUY, 0.1, 59_000);
      // per order it read about 120 plus costs; the venue may stop all 0.2 at 59,000, about 200 plus costs
      expect(perOrder).toBeLessThan(140);
      expect(whole).toBeGreaterThan(200);
      expect(committed(decide(longBook(wideMax), add))).toBeCloseTo(whole, 4);
      // at the default $100 the held position alone risks about 106 at 59,000: nothing more fits beside it
      expect(enforceOpeningRisk(longBook(), add, 'cap')).toMatchObject({
        send: false,
        decision: { kind: 'refuse', reason: 'exceedsMaxLoss' },
      });
      // admitted and reserved, the next book reads it exactly as the gate priced it
      const outcome = enforceOpeningRisk(longBook(wideMax), add, 'refuse');
      expect(outcome).toMatchObject({ send: true, sends: [{ nativeSize: 0.1, bracketStop: 59_000 }] });
      const state = reserveSend(NO_RESERVATIONS, send('c1', 0.1, { bracketStop: 59_000 }));
      expect(
        readEnforcedRiskBudget(withReservations(longBook(wideMax), state, ACCOUNT, SYMBOL), LONG)?.committedLoss,
      ).toBeCloseTo(whole, 4);
    });

    it('the short side mirrors it', () => {
      const add = marketSell(60_000, 0.1, { attachedStop: 61_000 });
      const whole = heldShort(60_000, 0.1, 61_000) + addedShort(MARKET_SELL, 0.1, 61_000);
      expect(whole).toBeGreaterThan(200);
      expect(committed(decide(shortBook(wideMax), add))).toBeCloseTo(whole, 4);
      expect(decide(shortBook(), add)).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
      // a nearer attached stop widens nothing: the position's own 60,200 still bounds every lot
      const nearer = marketSell(60_000, 0.1, { attachedStop: 60_100 });
      expect(committed(decide(shortBook(wideMax), nearer))).toBeCloseTo(
        heldShort(60_000, 0.1, 60_200) + addedShort(MARKET_SELL, 0.1, 60_200),
        4,
      );
    });

    it('a resting row or a reservation carrying a farther bracket prices the whole position there, the candidate included', () => {
      const bracketed = limitEntry(LONG, 59_900, 0.05, { id: 'v1', stopLoss: 59_000 });
      const reserved = reserveSend(
        NO_RESERVATIONS,
        send('c1', 0.05, { price: 59_900, marketFilled: false, bracketStop: 59_000 }),
      );
      const books = {
        'its row': longBook({ ...wideMax, orders: [bracketed] }),
        'its reservation': withReservations(longBook(wideMax), reserved, ACCOUNT, SYMBOL),
        'its row and reservation': withReservations(
          longBook({ ...wideMax, orders: [limitEntry(LONG, 59_900, 0.05, { id: 'v1', clientOrderId: 'c1' })] }),
          reserved,
          ACCOUNT,
          SYMBOL,
        ),
      };
      const resting = heldLong(60_000, 0.1, 59_000) + addedLong(59_900, 0.05, 59_000);
      for (const [name, book] of Object.entries(books)) {
        expect(readEnforcedRiskBudget(book, LONG)?.committedLoss, name).toBeCloseTo(resting, 4);
        // a riding market add carries no bracket, yet a resting entry's may govern it too
        expect(committed(decide(book, marketBuy(60_000, 0.01))), name).toBeCloseTo(
          resting + addedLong(MARKET_BUY, 0.01, 59_000),
          4,
        );
      }
      // the short mirror, and at the default max loss every opening refuses: the trade is over-risked
      const short = shortBook({ orders: [limitEntry(SHORT, 60_100, 0.05, { id: 'v2', stopLoss: 61_000 })] });
      expect(readEnforcedRiskBudget(short, SHORT)?.committedLoss).toBeCloseTo(
        heldShort(60_000, 0.1, 61_000) + addedShort(60_100, 0.05, 61_000),
        4,
      );
      expect(decide(short, marketSell(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
      expect(decide(short, marketBuy(60_000, 0.05, { reduceOnly: true }))).toMatchObject({ kind: 'allow' });
    });

    it('sized and laddered stops read fail-closed: the whole position at the farthest stop of any size', () => {
      // E's ladder: 0.05 at 59,500 and the full stop at 59,000; an add with its own 59,800
      const ladder = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [stopOrder(LONG, 59_500, 0.05, { id: 'partial' }), stopOrder(LONG, 59_000, 0, { id: 'full' })],
          ...extra,
        });
      expect(committed(decide(ladder(wideMax), marketBuy(60_000, 0.02, { attachedStop: 59_800 })))).toBeCloseTo(
        heldLong(60_000, 0.1, 59_000) + addedLong(MARKET_BUY, 0.02, 59_000),
        4,
      );
      // Q6's sized ladder (0.05 at 59,500 and 0.05 at 59,000, no full stop): the last sized stop bounds every lot
      const sized = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [stopOrder(LONG, 59_500, 0.05, { id: 'partial' }), stopOrder(LONG, 59_000, 0.05, { id: 'last' })],
          ...extra,
        });
      expect(committed(decide(sized(wideMax), marketBuy(60_000, 0.02, { attachedStop: 59_500 })))).toBeCloseTo(
        heldLong(60_000, 0.1, 59_000) + addedLong(MARKET_BUY, 0.02, 59_000),
        4,
      );
      // an attached stop past the ladder sets the bound itself
      expect(committed(decide(sized(wideMax), marketBuy(60_000, 0.02, { attachedStop: 58_500 })))).toBeCloseTo(
        heldLong(60_000, 0.1, 58_500) + addedLong(MARKET_BUY, 0.02, 58_500),
        4,
      );
      // riding a sized ladder still needs its own stop, and with no bracket in play the walk prices slice by slice
      expect(decide(sized(), marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'needsAttachedStop' });
      expect(readEnforcedRiskBudget(ladder(), LONG)?.committedLoss).toBeCloseTo(80.92, 2);
    });

    it('a hedge leg prices on its own: the farther bracket covers its leg, never the other one', () => {
      const hedged = { positionMode: PositionMode.Hedged };
      const book = enforcedRiskBook({
        ...wideMax,
        positions: [
          openPosition(LONG, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
          openPosition(SHORT, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
        ],
        orders: [
          stopOrder(LONG, 59_800, 0, { id: 'long-stop', positionSide: LONG } as Partial<Order>),
          stopOrder(SHORT, 60_200, 0, { id: 'short-stop', positionSide: SHORT } as Partial<Order>),
          limitEntry(SHORT, 60_100, 0.05, { id: 'v2', stopLoss: 61_000 }),
        ],
      });
      expect(committed(decide(book, marketBuy(60_000, 0.1, { positionSide: LONG, attachedStop: 59_000 })))).toBeCloseTo(
        heldLong(60_000, 0.1, 59_000) + addedLong(MARKET_BUY, 0.1, 59_000),
        4,
      );
      // the short leg's resting entry and its 61,000 bracket govern only the short leg
      expect(readEnforcedRiskBudget(book, SHORT)?.committedLoss).toBeCloseTo(
        heldShort(60_000, 0.1, 61_000) + addedShort(60_100, 0.05, 61_000),
        4,
      );
      expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBeCloseTo(heldLong(60_000, 0.1, 59_800), 4);
    });

    it('an entry with no bracket of its own that fills after a nearer bracket may have flattened the trade is beyond the last stop', () => {
      // stopped at 59,000 with a riding buy resting at 59,500: an add whose 59,800 replaces the position's stop
      // closes everything at 59,800, and the buy then opens at 59,500 with nothing to close it
      // the riding buy's row shows no stop: the record holds the position's stop alone (round 15)
      const book = enforcedRiskBook({
        positions: [openPosition(LONG, 0.1, 60_000)],
        orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' }), limitEntry(LONG, 59_500, 0.01, { id: 'riding' })],
        farthestBrackets: { long: 59_000 },
        ...wideMax,
      });
      expect(decide(book, marketBuy(60_000, 0.01, { attachedStop: 59_800 }))).toMatchObject({
        kind: 'refuse',
        reason: 'beyondLastStop',
      });
      // riding, or with its own stop past the riding buy, the add is priced
      expect(decide(book, marketBuy(60_000, 0.01)).kind).toBe('fits');
      expect(decide(book, marketBuy(60_000, 0.01, { attachedStop: 59_400 })).kind).toBe('fits');
      // a resting entry carrying 59,700 does the same to the riding buy: every opening refuses, reducing passes
      const resting = enforcedRiskBook({
        ...wideMax,
        positions: [openPosition(LONG, 0.1, 60_000)],
        orders: [
          stopOrder(LONG, 59_000, 0, { id: 'stop' }),
          limitEntry(LONG, 59_900, 0.01, { id: 'bracketed', stopLoss: 59_700 }),
          limitEntry(LONG, 59_500, 0.01, { id: 'riding' }),
        ],
        farthestBrackets: { long: 59_000 },
      });
      const budget = readEnforcedRiskBudget(resting, LONG);
      expect(budget?.entriesBeyondLastStop).toBe(1);
      expect(budget?.committedLoss).toBe(Infinity);
      expect(decide(resting, marketBuy(60_000, 0.001, { attachedStop: 59_000 }))).toMatchObject({
        reason: 'beyondLastStop',
      });
      expect(decide(resting, marketSell(60_000, 0.1, { reduceOnly: true }))).toMatchObject({ kind: 'allow' });
    });

    describe('round 16: a resting entry carries its own stop, so a take profit or close flattening first strands nothing', () => {
      const limitSell = (price: number, nativeSize: number) => ({
        side: OrderSide.Sell,
        legs: [{ price, nativeSize, marketFilled: false }],
      });
      /** Long 0.05 @ 60,000 stopped at 59,800 with a take profit at 61,000 (review A B1). */
      const tpLong = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({
          positions: [openPosition(LONG, 0.05, 60_000)],
          orders: [
            stopOrder(LONG, 59_800, 0, { id: 'stop' }),
            limitEntry(SHORT, 61_000, 0.05, { id: 'tp', reduceOnly: true }),
          ],
          plannedStops: { long: 59_800 },
          ...extra,
        });
      const tpShort = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({
          positions: [openPosition(SHORT, 0.05, 60_000)],
          orders: [
            stopOrder(SHORT, 60_200, 0, { id: 'stop' }),
            limitEntry(LONG, 59_000, 0.05, { id: 'tp', reduceOnly: true }),
          ],
          plannedStops: { short: 60_200 },
          ...extra,
        });

      it('review A B1: a resting rider is sent with the farthest stop it was priced at, and still has it once flat', () => {
        for (const [side, book, candidate, fill, stop, held, added] of [
          [LONG, tpLong, limitBuy(59_900, 0.02), 59_900, 59_800, heldLong, addedLong],
          [SHORT, tpShort, limitSell(60_100, 0.02), 60_100, 60_200, heldShort, addedShort],
        ] as const) {
          const outcome = enforceOpeningRisk(book(), candidate, 'refuse');
          expect(outcome).toMatchObject({
            send: true,
            sends: [{ nativeSize: 0.02, reserve: 'send', bracketStop: stop }],
          });
          const state = reserveSend(
            NO_RESERVATIONS,
            send('c1', 0.02, { side: candidate.side, price: fill, marketFilled: false, bracketStop: stop }),
          );
          // open, it costs nothing the position's stop did not already price
          expect(
            readEnforcedRiskBudget(withReservations(book(), state, ACCOUNT, SYMBOL), side)?.committedLoss,
          ).toBeCloseTo(held(60_000, 0.05, stop) + added(fill, 0.02, stop), 4);
          // the take profit (or a reduce-only close) flattens the position and the venue drops its stop: the entry
          // still rests with its own stop, so filling later it loses no more than that, and openings stay gated
          const flat = withReservations(
            enforcedRiskBook({ plannedStops: side === LONG ? { long: stop } : { short: stop } }),
            state,
            ACCOUNT,
            SYMBOL,
          );
          expect(readEnforcedRiskBudget(flat, side)).toMatchObject({ entriesBeyondLastStop: 0 });
          expect(readEnforcedRiskBudget(flat, side)?.committedLoss).toBeCloseTo(added(fill, 0.02, stop), 4);
          const more = side === LONG ? marketBuy(60_000, 0.001) : marketSell(60_000, 0.001);
          expect(decide(flat, more).kind).toBe('fits');
          // a resting trigger entry rides the same way
          const trigger = {
            ...candidate,
            legs: [{ price: fill, trigger: fill, nativeSize: 0.02, marketFilled: true }],
          };
          expect(enforceOpeningRisk(book(), trigger, 'refuse')).toMatchObject({ sends: [{ bracketStop: stop }] });
        }
      });

      it('an at-once rider still carries none: it is part of the position before anything can flatten it', () => {
        const outcome = enforceOpeningRisk(tpLong(), marketBuy(60_000, 0.01), 'refuse');
        expect(outcome).toMatchObject({
          send: true,
          sends: [{ nativeSize: 0.01, reserve: 'send', bracketStop: null }],
        });
        // its reservation counts as filled at once, never walked: nothing closes the trade before it
        const state = reserveSend(NO_RESERVATIONS, send('c1', 0.01, { bracketStop: null }));
        expect(
          readEnforcedRiskBudget(withReservations(tpLong(), state, ACCOUNT, SYMBOL), LONG)?.committedLoss,
        ).toBeCloseTo(heldLong(60_000, 0.05, 59_800) + addedLong(MARKET_BUY, 0.01, 59_800), 4);
        // a resting rider reserved with no bracket (sent before round 16) is still stranded once flat: openings refuse
        const legacy = reserveSend(
          NO_RESERVATIONS,
          send('c1', 0.01, { price: 59_900, marketFilled: false, bracketStop: null }),
        );
        const flat = withReservations(enforcedRiskBook({ plannedStops: { long: 59_800 } }), legacy, ACCOUNT, SYMBOL);
        expect(readEnforcedRiskBudget(flat, LONG)?.entriesBeyondLastStop).toBe(1);
        expect(decide(flat, marketBuy(60_000, 0.001))).toMatchObject({ reason: 'beyondLastStop' });
      });

      it('where the host cannot attach a stop to a resting order, only an at-once order rides; a resting one needs its own', () => {
        const message =
          "Not sent. This venue can't attach a stop loss to a resting order of this type. Send it as a market order instead.";
        for (const capability of [false, undefined]) {
          // unreadable fails closed, as false does
          const book = { ...tpLong(), attachedStopOnResting: capability as boolean };
          for (const candidate of [
            limitBuy(59_900, 0.02),
            {
              ...limitBuy(59_900, 0.02),
              legs: [{ price: 59_900, trigger: 59_900, nativeSize: 0.02, marketFilled: true }],
            },
            // a marketable limit can still rest the part it does not fill
            limitBuy(60_010, 0.02),
          ]) {
            expect(enforceOpeningRisk(book, candidate, 'cap')).toMatchObject({
              send: false,
              decision: { kind: 'refuse', reason: 'restingNeedsStop' },
              message,
            });
          }
          expect(enforceOpeningRisk(book, marketBuy(60_000, 0.01), 'refuse')).toMatchObject({
            send: true,
            sends: [{ bracketStop: null }],
          });
          expect(enforceOpeningRisk(book, limitBuy(59_900, 0.02, { attachedStop: 59_700 }), 'refuse')).toMatchObject({
            send: true,
            sends: [{ bracketStop: 59_700 }],
          });
          // flat, a resting order's planned stop is attached by the host too: where it cannot, the same applies
          const flat = {
            ...enforcedRiskBook({ plannedStops: { long: 59_800 } }),
            attachedStopOnResting: capability as boolean,
          };
          // round 17 (NX): with only a planned stop no stop the trader adds can clear it either, so the message
          // offers only the market order; with no planned stop it is `noStop`, whose text advises nothing
          expect(enforceOpeningRisk(flat, limitBuy(59_900, 0.02), 'cap')).toMatchObject({
            send: false,
            decision: { reason: 'restingNeedsStop' },
            message,
          });
          const unplanned = { ...enforcedRiskBook(), attachedStopOnResting: capability as boolean };
          expect(enforceOpeningRisk(unplanned, limitBuy(59_900, 0.02), 'cap')).toMatchObject({
            send: false,
            decision: { reason: 'noStop' },
            messageInfo: expect.any(Object),
            message: 'Not sent. The trade has no stop loss.',
          });
          expect(enforceOpeningRisk(flat, marketBuy(60_000, 0.01), 'refuse')).toMatchObject({
            sends: [{ bracketStop: 59_800 }],
          });
          // reduce-only orders and closes always pass
          expect(decide(book, { ...limitBuy(61_000, 0.05), side: OrderSide.Sell, reduceOnly: true }).kind).toBe(
            'allow',
          );
        }
      });

      it('review A N1: a sized stop that flattens the trade once a bracket replaced the whole stop strands an entry with no bracket', () => {
        // simulator seed 91,000,947: the bracket replaces the whole 58,787, the sized 59,942 closes all 0.091, the
        // bracket dies with the position, and the entry with no bracket of its own fills at 59,746 with no stop
        const book = withReservations(
          enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 200 },
            positions: [openPosition(LONG, 0.083, 60_224)],
            orders: [stopOrder(LONG, 58_787, 0, { id: 'whole' }), stopOrder(LONG, 59_942, 0.108, { id: 'sized' })],
            farthestBrackets: { long: 58_575 },
          }),
          reserveSend(NO_RESERVATIONS, send('r1', 0.061, { price: 59_746, marketFilled: false, bracketStop: null })),
          ACCOUNT,
          SYMBOL,
        );
        // it was capped at 0.008
        expect(decide(book, marketBuy(60_000, 1, { attachedStop: 58_988 }))).toMatchObject({
          kind: 'refuse',
          reason: 'beyondLastStop',
        });
        // with no bracket in play nothing replaces the whole stop: the per-order walk prices it as before
        expect(decide(book, marketBuy(60_000, 0.001)).kind).not.toBe('refuse');
      });

      it('a beyondLastStop caused by unread stops names those entries and says to cancel them', () => {
        const book = enforcedRiskBook({
          ...wideMax,
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [
            stopOrder(LONG, 59_000, 0, { id: 'stop' }),
            limitEntry(LONG, 59_900, 0.01, { id: 'u1' }),
            limitEntry(LONG, 59_500, 0.01, { id: 'u2' }),
          ],
          farthestBrackets: { long: 59_000 },
        });
        const u2 = { orderId: 'u2', side: OrderSide.Buy, price: 59_500, nativeSize: 0.01 };
        expect(enforceOpeningRisk(book, marketBuy(60_000, 0.001), 'cap')).toEqual({
          send: false,
          decision: {
            kind: 'refuse',
            reason: 'beyondLastStop',
            reducingSize: 0,
            openingSize: 0.001,
            unknownBracketEntries: [u2],
          },
          messageInfo: expect.any(Object),
          message:
            'Not sent. The resting entry buy 0.01 at 59500 has no stop loss this app can read, so an entry may fill after the trade has closed, with no stop to close it. Cancel it.',
        });
        // cancelling it clears the side
        const cancelled = { ...book, orders: book.orders.filter((o) => o.id !== 'u2') };
        expect(decide(cancelled, marketBuy(60_000, 0.001)).kind).toBe('fits');
        // a legacy entry with no bracket stranded by a known bracket is not cleared by cancelling an unread one
        const mixed = withReservations(
          enforcedRiskBook({
            ...wideMax,
            positions: [openPosition(LONG, 0.1, 60_000)],
            orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' }), limitEntry(LONG, 59_900, 0.01, { stopLoss: 59_850 })],
          }),
          reserveSend(NO_RESERVATIONS, send('r1', 0.01, { price: 59_500, marketFilled: false, bracketStop: null })),
          ACCOUNT,
          SYMBOL,
        );
        const refused = enforceOpeningRisk(mixed, marketBuy(60_000, 0.001), 'cap');
        expect(refused).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
        expect(
          refused.send === false && refused.decision.kind === 'refuse' && refused.decision.unknownBracketEntries,
        ).toEqual([expect.objectContaining({ side: OrderSide.Buy, nativeSize: 0.01, price: 59_900 })]);
        expect(refused.send === false && refused.message).toBe(
          'Not sent. Cancel the resting entry buy 0.01 at 59900, then retry this order.',
        );
      });

      it('review A N4: a fill the position does not hold yet is named as a fill, to wait out rather than cancel', () => {
        const state = recordFill(
          NO_RESERVATIONS,
          { ...fill('elsewhere', 0.01, 1, 59_950), clientOrderId: undefined },
          0.05,
        );
        const book = withReservations(tpLong({ farthestBrackets: {} }), state, ACCOUNT, SYMBOL);
        const outcome = enforceOpeningRisk(book, marketBuy(60_000, 0.001), 'cap');
        expect(outcome).toMatchObject({
          send: false,
          decision: {
            reason: 'unknownBracket',
            unknownBracketEntries: [{ side: OrderSide.Buy, price: 59_950, nativeSize: 0.01, filled: true }],
          },
          messageInfo: expect.any(Object),
          message:
            'Not sent. The fill buy 0.01 at 59950, not in the position yet, has no stop loss this app can read, so its risk cannot be measured. Retry when the position updates.',
        });
        expect(
          unknownBracketMessage([
            { orderId: 'u1', side: OrderSide.Buy, price: 59_900, nativeSize: 0.05 },
            { side: OrderSide.Buy, price: 59_950, nativeSize: 0.01, filled: true },
          ]),
        ).toBe(
          'The resting entry buy 0.05 at 59900 has no stop loss this app can read, so its risk cannot be measured. Cancel it. The fill buy 0.01 at 59950, not in the position yet, has no stop loss this app can read, so its risk cannot be measured. Retry when the position updates.',
        );
      });

      it('review B B1: flat, an amend widening an unread entry stop is priced at its new bracket, not only at the record', () => {
        const book = (orders: Order[]) =>
          enforcedRiskBook({
            maxLoss: { kind: 'amount', value: 50 },
            plannedStops: { short: 61_365 },
            farthestBrackets: { short: 61_365 },
            orders,
          });
        const truth = addedShort(60_955, 0.075, 61_808);
        expect(truth).toBeCloseTo(70.9, 1);
        for (const shows of [false, true]) {
          const row = limitEntry(SHORT, 60_955, 0.075, { id: 'v1', ...(shows ? { stopLoss: 61_365 } : {}) });
          const state = reserveRestingEntries(NO_RESERVATIONS, book([row]), ACCOUNT, SYMBOL, { at: 0, hedged: false });
          const amended = reserveAmend(
            state,
            amendOf('a1', 60_955, 0.075, { venueOrderId: 'v1', side: OrderSide.Sell, bracketStop: 61_808 }),
          );
          const before = withReservations(book([row]), state, ACCOUNT, SYMBOL);
          const after = withReservations(book([row]), amended, ACCOUNT, SYMBOL);
          // the host has not folded 61,808 into its record yet: the gate read 37.64 at the record and allowed it
          if (shows) expect(readEnforcedRiskBudget(after, SHORT)?.committedLoss).toBeCloseTo(truth, 4);
          else expect(readEnforcedRiskBudget(after, SHORT)?.committedLoss).toBe(Infinity);
          const decision = decideEntryStopAmend(before, after, SHORT, {
            ...(shows ? { fromStop: 61_365 } : {}),
            toStop: 61_808,
          });
          expect(decision).toMatchObject({
            kind: 'refuse',
            reason: shows ? 'exceedsMaxLoss' : 'overRisked',
            messageInfo: expect.any(Object),
            message: shows
              ? "Entry's stop loss not moved farther. That price risks more than the max loss. Moving it closer still works."
              : "Entry's stop loss not added. The trade already risks more than the max loss.",
          });
          // answered, the amend's bracket still counts until the reservation leaves
          const answered = acknowledgeSend(amended, 'a1', { readAfter: 1, accepted: true });
          const counted = readEnforcedRiskBudget(
            withReservations(book([row]), answered, ACCOUNT, SYMBOL),
            SHORT,
          )?.committedLoss;
          if (shows) expect(counted).toBeCloseTo(truth, 4);
          else expect(counted).toBe(Infinity);
        }
      });

      it('NX: decideEntryStopAmend prices the new stop in the record itself, so the host may fold it after deciding', () => {
        // open long 0.1 stopped at 59,800 beside a row whose stop this venue never reports, record 59,800: a farther
        // 59,000 added to it would take the whole position to about 155 against a max of 100
        const row = limitEntry(LONG, 59_900, 0.05, { id: 'u1' });
        const book = longBook({ orders: [row], farthestBrackets: { long: 59_800 } });
        const state = reserveRestingEntries(NO_RESERVATIONS, book, ACCOUNT, SYMBOL, { at: 0, hedged: false });
        const amended = reserveAmend(state, amendOf('a1', 59_900, 0.05, { venueOrderId: 'u1', bracketStop: 59_000 }));
        const before = withReservations(book, state, ACCOUNT, SYMBOL);
        const refused = {
          kind: 'refuse',
          reason: 'exceedsMaxLoss',
          messageInfo: expect.any(Object),
          message: "Entry's stop loss not added. That price risks more than the max loss.",
        };
        // the host has not folded 59,000 into its record: the reserved amend and the internal fold each price it
        expect(
          decideEntryStopAmend(before, withReservations(book, amended, ACCOUNT, SYMBOL), LONG, { toStop: 59_000 }),
        ).toMatchObject(refused);
        expect(decideEntryStopAmend(before, before, LONG, { toStop: 59_000 })).toMatchObject(refused);
        // folded first it is the same, and one within the record or the max loss passes
        const foldedBook = longBook({ orders: [row], farthestBrackets: { long: 59_000 } });
        expect(
          decideEntryStopAmend(before, withReservations(foldedBook, amended, ACCOUNT, SYMBOL), LONG, {
            toStop: 59_000,
          }),
        ).toMatchObject(refused);
        expect(decideEntryStopAmend(before, before, LONG, { toStop: 59_850 })).toEqual({ kind: 'allow' });
        expect(decideEntryStopAmend(before, before, LONG, { toStop: 59_700 })).toEqual({ kind: 'allow' });
      });

      it('review A N2: where adding a stop cannot unblock, the refusal says to cancel the entry', () => {
        // no record: the amend refuses, and an accepted one would leave the stop unread, so only cancelling helps
        const book = longBook({ ...wideMax, orders: [limitEntry(LONG, 59_900, 0.05, { id: 'u1' })] });
        expect(decideEntryStopAmend(book, book, LONG, { toStop: 59_700 })).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message:
            "Entry's stop loss not added. The resting entry buy 0.05 at 59900 has no stop loss this app can read, so its risk cannot be measured. Cancel it.",
          unknownBracketEntries: [{ orderId: 'u1', side: OrderSide.Buy, price: 59_900, nativeSize: 0.05 }],
        });
        expect(decideEntryStopAmend(book, book, LONG, { toStop: null })).toMatchObject({
          reason: 'removesEntryStop',
          messageInfo: expect.any(Object),
          message:
            "Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. Cancel the entry instead.",
        });
      });

      it('review B F1: a resting entry with its own stop past the position stop reads on the next book as the gate priced it', () => {
        const book = (state = NO_RESERVATIONS) =>
          withReservations(
            enforcedRiskBook({
              maxLoss: { kind: 'amount', value: 500 },
              positions: [openPosition(LONG, 0.256, 60_223)],
              orders: [stopOrder(LONG, 59_543, 0, { id: 'stop' })],
            }),
            state,
            ACCOUNT,
            SYMBOL,
          );
        const whole = heldLong(60_223, 0.256, 58_639) + addedLong(59_124, 0.107, 58_639);
        const decision = decide(book(), limitBuy(59_124, 0.107, { attachedStop: 58_639 }));
        expect(decision).toMatchObject({ kind: 'fits' });
        expect(committed(decision)).toBeCloseTo(whole, 4);
        const state = reserveSend(
          NO_RESERVATIONS,
          send('c1', 0.107, { price: 59_124, marketFilled: false, bracketStop: 58_639 }),
        );
        // it read as filling past the last stop, unbounded, and refused every further opening
        expect(readEnforcedRiskBudget(book(state), LONG)).toMatchObject({ entriesBeyondLastStop: 0 });
        expect(readEnforcedRiskBudget(book(state), LONG)?.committedLoss).toBeCloseTo(whole, 4);
        expect(decide(book(state), marketBuy(60_000, 0.001)).kind).not.toBe('refuse');
      });
    });

    describe("round 17: a market rider's unabsorbed fill never wedges a flat side", () => {
      // A market rider: an at-once opening admitted riding an open position's stops, reserved with `bracketStop: null`.
      // Its fill blocks the side once the position is flat and no frame has absorbed it: it has no stop of its own.
      // Only evidence releases it: (a) a position frame that absorbs the fill, (b) a venue read issued no earlier than
      // its `readAfter` proving the order gone, (c) the trader's Clear. Elapsed time alone releases nothing.
      const sides = [
        { side: LONG, buy: OrderSide.Buy, close: OrderSide.Sell, stop: 59_800, sign: 1 },
        { side: SHORT, buy: OrderSide.Sell, close: OrderSide.Buy, stop: 60_200, sign: -1 },
      ] as const;
      type Case = (typeof sides)[number];
      const plan = (c: Case) => (c.side === LONG ? { long: c.stop } : { short: c.stop });
      const openBook = (c: Case) =>
        enforcedRiskBook({
          positions: [openPosition(c.side, 0.05, 60_000)],
          orders: [stopOrder(c.side, c.stop, 0, { id: 'stop' })],
          plannedStops: plan(c),
        });
      const flatBook = (c: Case, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforcedRiskBook({ plannedStops: plan(c), ...extra });
      const rider = (c: Case, size: number) => (c.side === LONG ? marketBuy(60_000, size) : marketSell(60_000, size));
      const outcome = (c: Case, state: EnforcedRiskReservations, extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
        enforceOpeningRisk(withReservations(flatBook(c, extra), state, ACCOUNT, SYMBOL), rider(c, 0.001), 'refuse');
      /**
       * The host's own Clear guard (TEAL-469): nothing of this device's working or in flight on the side. A send is in
       * flight until resolved: `answered`, or by a venue read issued no earlier than its `readAfter` (`latestRead`). A
       * timeout alone resolves nothing; an answered order still working is refused through the book.
       */
      const hostMayClear = (
        c: Case,
        state: EnforcedRiskReservations,
        book: ReturnType<typeof flatBook>,
        answered: readonly string[],
        latestRead = -Infinity,
      ) =>
        !book.orders.some((o) => isWorkingOpeningOrder(o, c.buy)) &&
        state.sends.every(
          (r) =>
            r.side !== c.buy || answered.includes(r.sendId) || (r.readAfter !== undefined && latestRead >= r.readAfter),
        );
      /**
       * Long (or short) 0.05 @ 60,000 stopped at the planned stop; the rider (0.01) is admitted with `bracketStop:
       * null`, `heard` of its fill reaches `recordFill` at 5, the take profit closes everything at 6 and the store
       * reads flat with no frame absorbing yet. Acked at the answer unless `ack` is false.
       */
      const flattened = (
        c: Case,
        heard: number,
        ack: ReservationAck | false = { venueOrderIds: ['v1'], readAfter: 10 },
      ) => {
        expect(enforceOpeningRisk(openBook(c), rider(c, 0.01), 'refuse')).toMatchObject({
          send: true,
          sends: [{ nativeSize: 0.01, bracketStop: null }],
        });
        let state = reserveSend(NO_RESERVATIONS, send('r1', 0.01, { side: c.buy, bracketStop: null }));
        if (ack) state = acknowledgeSend(state, 'r1', ack);
        if (heard > 0) state = recordFill(state, fill('r1', heard, 5, 60_030, c.buy), c.sign * 0.05);
        state = recordFill(
          state,
          { ...fill('tp', 0.06, 6, c.side === LONG ? 61_000 : 59_000, c.close), clientOrderId: undefined },
          // the store may already show the rider's lot, heard or not
          c.sign * 0.06,
        );
        // blocked: the fill (or the unheard rest of the rider) has no stop of its own once the position's is gone
        expect(outcome(c, state)).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
        return state;
      };

      it('(a) a position frame that absorbs the fill releases it', () => {
        for (const c of sides) {
          const state = absorbFills(flattened(c, 0.01), ACCOUNT, SYMBOL, { net: 0 });
          expect(state).toEqual(NO_RESERVATIONS);
          expect(outcome(c, state)).toMatchObject({ send: true });
          // a frame older than both fills proves nothing yet: the side waits for the next one
          const stale = absorbFills(flattened(c, 0.01), ACCOUNT, SYMBOL, { net: c.sign * 0.05 });
          expect(outcome(c, stale)).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
          expect(outcome(c, absorbFills(stale, ACCOUNT, SYMBOL, { net: 0 }))).toMatchObject({ send: true });
        }
      });

      it('(b) a venue read issued no earlier than readAfter that proves the order gone releases it, fill heard or not', () => {
        for (const c of sides) {
          // its fill event was lost: no frame can credit it, and a read before readAfter proves nothing
          let state = absorbFills(flattened(c, 0), ACCOUNT, SYMBOL, { net: 0 });
          expect(held(state)).toEqual(['r1']);
          expect(outcome(c, state)).toMatchObject({ send: false });
          state = applyVenueRead(state, ACCOUNT, SYMBOL, read(9, 0));
          expect(outcome(c, state)).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
          // a read at readAfter that still lists the order live releases nothing either
          const live = applyVenueRead(
            state,
            ACCOUNT,
            SYMBOL,
            read(10, 0, [{ id: 'v1', status: OrderStatus.Open, side: c.buy }]),
          );
          expect(outcome(c, live)).toMatchObject({ send: false });
          for (const orders of [[], [{ id: 'v1', status: OrderStatus.Closed, side: c.buy }]]) {
            const released = applyVenueRead(state, ACCOUNT, SYMBOL, read(10, 0, orders));
            expect(released).toEqual(NO_RESERVATIONS);
            expect(outcome(c, released)).toMatchObject({ send: true });
          }
          // a send that timed out with no venue id: released once no opening order is open on its side at all
          const timedOut = flattened(c, 0, { readAfter: 10 });
          expect(outcome(c, applyVenueRead(timedOut, ACCOUNT, SYMBOL, read(10, 0)))).toMatchObject({ send: true });
          // while any opening order rests on its side the read cannot tell it from the rider: the trader's cancel
          // (never gated) is what lets the next read release it, and until then the host's Clear guard refuses too
          const entry = { id: 'e1', clientOrderId: 'e1', status: OrderStatus.Open, side: c.buy };
          const besideEntry = applyVenueRead(timedOut, ACCOUNT, SYMBOL, read(10, 0, [entry]));
          expect(held(besideEntry)).toEqual(['r1']);
          const cancelled = applyVenueRead(
            besideEntry,
            ACCOUNT,
            SYMBOL,
            read(11, 0, [{ ...entry, status: OrderStatus.Canceled }]),
          );
          expect(outcome(c, cancelled)).toMatchObject({ send: true });
          // never answered: no read releases it until the ack or timeout sets readAfter, which itself releases nothing
          const unanswered = flattened(c, 0, false);
          expect(outcome(c, applyVenueRead(unanswered, ACCOUNT, SYMBOL, read(100, 0)))).toMatchObject({ send: false });
          const answered = acknowledgeSend(unanswered, 'r1', { readAfter: 10 });
          expect(outcome(c, answered)).toMatchObject({ send: false });
          expect(outcome(c, applyVenueRead(answered, ACCOUNT, SYMBOL, read(10, 0)))).toMatchObject({ send: true });
        }
      });

      it("(c) the trader's Clear releases it once the host's guards allow it, pricing what the position may not hold at the record", () => {
        for (const c of sides) {
          for (const heard of [0.01, 0.004, 0]) {
            // the host's guards: confirmed, the generation bumped, and nothing of this device working or in flight
            const inFlight = flattened(c, heard, false);
            expect(hostMayClear(c, inFlight, flatBook(c), [])).toBe(false);
            const state = acknowledgeSend(inFlight, 'r1', { venueOrderIds: ['v1'], readAfter: 10 });
            expect(hostMayClear(c, state, flatBook(c), ['r1'])).toBe(true);
            const cleared = clearReservation(state, 'r1', 20);
            expect(held(cleared)).toEqual([]);
            // what the position may not hold yet still counts, now at the record rather than unbounded
            expect(outcome(c, cleared)).toMatchObject({ send: true });
            // with the record unreadable it fails closed until a frame or read shows the position
            expect(outcome(c, cleared, { farthestBrackets: {} })).toMatchObject({
              send: false,
              decision: { reason: 'unknownBracket' },
            });
            const shown =
              heard === 0.01
                ? absorbFills(cleared, ACCOUNT, SYMBOL, { net: 0 })
                : applyVenueRead(cleared, ACCOUNT, SYMBOL, read(20, 0));
            expect(outcome(c, shown, { farthestBrackets: {} })).toMatchObject({ send: true });
          }
          // a resting order of this device's on the side keeps the Clear refused: the trader cancels it first
          const resting = flatBook(c, { orders: [limitEntry(c.side, 60_000 - c.sign * 100, 0.01, { id: 'e1' })] });
          expect(hostMayClear(c, flattened(c, 0.01), resting, ['r1'])).toBe(false);
        }
      });

      it('(c) a timed-out rider keeps the Clear refused until a venue read issued no earlier than readAfter resolves it', () => {
        for (const c of sides) {
          // part or none of its fill heard: a fill heard whole is absorbed by any flat position, path (a)
          for (const heard of [0.004, 0]) {
            // timed out: its outcome is unknown and the order may be working, so it is still in flight
            const timedOut = flattened(c, heard, { readAfter: 10 });
            expect(hostMayClear(c, timedOut, flatBook(c), [])).toBe(false);
            expect(hostMayClear(c, timedOut, flatBook(c), [], 100)).toBe(true);
            // a read before readAfter resolves nothing and releases nothing
            const early = applyVenueRead(timedOut, ACCOUNT, SYMBOL, read(9, 0));
            expect(held(early)).toEqual(['r1']);
            expect(hostMayClear(c, early, flatBook(c), [], 9)).toBe(false);
            expect(outcome(c, early)).toMatchObject({ send: false, decision: { reason: 'beyondLastStop' } });
            // the read at readAfter resolves the send and is path (b): it releases the rider outright
            const resolved = applyVenueRead(early, ACCOUNT, SYMBOL, read(10, 0));
            expect(held(resolved)).toEqual([]);
            expect(hostMayClear(c, resolved, flatBook(c), [], 10)).toBe(true);
            expect(outcome(c, resolved)).toMatchObject({ send: true });
            // where that read cannot release it (an entry rests beside it), it still resolves the send: once the
            // trader cancels the entry the Clear is allowed, and releases it
            const entry = limitEntry(c.side, 60_000 - c.sign * 100, 0.01, { id: 'e1' });
            const beside = applyVenueRead(
              early,
              ACCOUNT,
              SYMBOL,
              read(10, 0, [{ id: 'e1', clientOrderId: 'e1', status: OrderStatus.Open, side: c.buy }]),
            );
            expect(held(beside)).toEqual(['r1']);
            expect(hostMayClear(c, beside, flatBook(c, { orders: [entry] }), [], 10)).toBe(false);
            expect(hostMayClear(c, beside, flatBook(c), [], 9)).toBe(false);
            expect(hostMayClear(c, beside, flatBook(c), [], 10)).toBe(true);
            expect(outcome(c, clearReservation(beside, 'r1', 20))).toMatchObject({ send: true });
          }
        }
      });

      it('property: every run that ends flat with a market rider unabsorbed is released by any of the three paths, never wedged', () => {
        // Long or short, open beside a full stop; 1-3 market riders are admitted riding it (`bracketStop: null`) and
        // reserved; each is answered with a venue id, times out without one, or is still unanswered. Each fills at the
        // venue; its fill events are heard whole, in two parts, in part, or lost, and the store's frames absorb when
        // they come. A take profit (always heard: no reservation holds it) flattens the position, with or without a
        // frame after it. Every run left blocked is then released by one evidence path: (a) the flat frame, only where
        // every fill was heard; (b) a venue read issued at the latest readAfter; (c) the trader's Clear of every held
        // rider, once nothing of this device's is in flight. A timed-out send stays in flight until a read issued no
        // earlier than its readAfter resolves it, so the Clear first refuses and then follows that read, which is
        // itself path (b). Each must leave an opening that fits admitted.
        const RUNS = 2_000;
        const stats = {
          blocked: 0,
          wedged: 0,
          absorbed: 0,
          read: 0,
          cleared: 0,
          clearRefused: 0,
          lost: 0,
          timedOut: 0,
          unanswered: 0,
        };
        for (let run = 0; run < RUNS; run++) {
          const random = seededRandom(run + 1_700_001);
          const pick = (n: number) => Math.floor(random() * n);
          const c = sides[pick(2)];
          const sign = c.sign;
          const stop = c.side === LONG ? 59_400 + pick(500) : 60_600 - pick(500);
          const planned = c.side === LONG ? { long: stop } : { short: stop };
          const farther = random() < 0.5 ? stop - sign * pick(600) : stop;
          const farthestBrackets = c.side === LONG ? { long: farther } : { short: farther };
          const heldSize = (10 + pick(40)) * 0.001;
          const open = enforcedRiskBook({
            positions: [openPosition(c.side, heldSize, 60_000)],
            orders: [stopOrder(c.side, stop, 0, { id: 'stop' })],
            plannedStops: planned,
            farthestBrackets,
          });
          const flat = (extra: Parameters<typeof enforcedRiskBook>[0] = {}) =>
            enforcedRiskBook({ plannedStops: planned, farthestBrackets, ...extra });
          const fits = (state: EnforcedRiskReservations) =>
            enforceOpeningRisk(withReservations(flat(), state, ACCOUNT, SYMBOL), rider(c, 0.001), 'refuse').send;
          let state = NO_RESERVATIONS;
          const riders: { id: string; size: number; ack: 'venue' | 'timeout' | 'none' }[] = [];
          for (let i = 1 + pick(3); i > 0; i--) {
            const outcome = enforceOpeningRisk(
              withReservations(open, state, ACCOUNT, SYMBOL),
              rider(c, (1 + pick(10)) * 0.001),
              'cap',
            );
            if (!outcome.send) continue;
            const [part] = outcome.sends;
            expect(part.bracketStop).toBeNull();
            const id = `r${riders.length}`;
            state = reserveSend(state, send(id, part.nativeSize, { side: c.buy, bracketStop: null }));
            const roll = random();
            const ack = roll < 0.6 ? 'venue' : roll < 0.8 ? 'timeout' : 'none';
            if (ack === 'venue')
              state = acknowledgeSend(state, id, { venueOrderIds: [`v-${id}`], readAfter: 50 + pick(50) });
            if (ack === 'timeout') state = acknowledgeSend(state, id, { readAfter: 50 + pick(50) });
            riders.push({ id, size: part.nativeSize, ack });
          }
          if (riders.length === 0) continue;
          let t = 1;
          let position = sign * heldSize;
          let allHeard = true;
          for (const r of riders) {
            const roll = random();
            const parts =
              roll < 0.4 ? [r.size] : roll < 0.65 ? [r.size / 3, (2 * r.size) / 3] : roll < 0.85 ? [r.size / 2] : [];
            if (roll >= 0.65) allHeard = false;
            let filled = 0;
            for (const size of parts) {
              state = recordFill(
                state,
                fill(r.id, size, t++, 60_000 + sign * pick(60), c.buy),
                position + sign * filled,
              );
              filled += size;
            }
            position += sign * r.size;
            if (random() < 0.5) state = absorbFills(state, ACCOUNT, SYMBOL, { net: position });
          }
          if (!allHeard) stats.lost++;
          const total = Math.abs(position);
          state = recordFill(
            state,
            { ...fill('tp', total, t++, c.side === LONG ? 61_000 : 59_000, c.close), clientOrderId: undefined },
            position,
          );
          position = 0;
          if (random() < 0.5) state = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
          // under the premise every fill is heard before its frame, so once flat a frame always absorbs them
          if (allHeard && fits(absorbFills(state, ACCOUNT, SYMBOL, { net: 0 })) !== true) {
            throw new Error(`run ${run}: the flat frame did not release ${JSON.stringify(state)}`);
          }
          if (fits(state)) continue;
          stats.blocked++;
          // the host answers every send by its answer or timeout: that sets readAfter and releases nothing
          for (const r of riders.filter((o) => o.ack === 'none')) {
            stats.unanswered++;
            state = acknowledgeSend(state, r.id, { readAfter: 50 + pick(50) });
            if (fits(state)) throw new Error(`run ${run}: an ack released ${r.id}`);
          }
          if (riders.some((r) => r.ack === 'timeout')) stats.timedOut++;
          const paths = allHeard ? ['absorb', 'absorb', 'read', 'clear'] : ['read', 'clear'];
          const path = paths[pick(paths.length)];
          let released: EnforcedRiskReservations;
          if (path === 'absorb') {
            stats.absorbed++;
            released = absorbFills(state, ACCOUNT, SYMBOL, { net: 0 });
          } else if (path === 'read') {
            stats.read++;
            const issuedAt = Math.max(t, ...state.sends.map((r) => r.readAfter ?? 0));
            // a terminal row for a filled market order may come back too; it is not live
            const orders = riders
              .filter((r) => r.ack === 'venue' && random() < 0.5)
              .map((r) => ({ id: `v-${r.id}`, status: OrderStatus.Closed, side: c.buy }));
            released = applyVenueRead(state, ACCOUNT, SYMBOL, read(issuedAt, 0, orders));
          } else {
            stats.cleared++;
            const answered = riders.filter((r) => r.ack === 'venue').map((r) => r.id);
            let latestRead = -Infinity;
            let resolving = state;
            if (!hostMayClear(c, state, flat(), answered)) {
              // only a timed-out send, unresolved, refuses it; the read that resolves it is itself path (b)
              if (!state.sends.some((r) => !answered.includes(r.sendId)))
                throw new Error(`run ${run}: the host's guard refuses the Clear with every send answered`);
              stats.clearRefused++;
              latestRead = Math.max(t, ...state.sends.map((r) => r.readAfter ?? 0));
              resolving = applyVenueRead(state, ACCOUNT, SYMBOL, read(latestRead, 0));
              if (!hostMayClear(c, resolving, flat(), answered, latestRead))
                throw new Error(`run ${run}: a read at readAfter left the Clear refused`);
            }
            released = resolving.sends.reduce((at, r) => clearReservation(at, r.sendId, t + 1), resolving);
          }
          if (!fits(released)) {
            stats.wedged++;
            throw new Error(`run ${run}: ${path} left the side wedged: ${JSON.stringify(released)}`);
          }
        }
        expect(stats.wedged).toBe(0);
        expect(stats.blocked).toBeGreaterThan(RUNS / 3);
        expect(stats.absorbed).toBeGreaterThan(RUNS / 20);
        expect(stats.read).toBeGreaterThan(RUNS / 10);
        expect(stats.cleared).toBeGreaterThan(RUNS / 10);
        expect(stats.clearRefused).toBeGreaterThan(RUNS / 50);
        expect(stats.lost).toBeGreaterThan(RUNS / 5);
        expect(stats.timedOut).toBeGreaterThan(RUNS / 20);
        expect(stats.unanswered).toBeGreaterThan(RUNS / 20);
      }, 300_000);
    });

    it("an amend that removes a resting entry's bracket keeps the open position priced at the old one", () => {
      let state = reserveSend(
        NO_RESERVATIONS,
        send('c1', 0.02, { price: 59_900, marketFilled: false, bracketStop: 59_000 }),
      );
      state = acknowledgeSend(state, 'c1', { venueOrderIds: ['v1'], readAfter: 1 });
      const whole = heldLong(60_000, 0.1, 59_000) + addedLong(59_900, 0.02, 59_000);
      const read = (at: EnforcedRiskReservations, orders: Order[] = []) =>
        readEnforcedRiskBudget(withReservations(longBook({ ...wideMax, orders }), at, ACCOUNT, SYMBOL), LONG)
          ?.committedLoss;
      expect(read(state)).toBeCloseTo(whole, 4);
      const removed = reserveAmend(state, amendOf('a1', 59_900, 0.02, { bracketStop: null }));
      const row = limitEntry(LONG, 59_900, 0.02, { id: 'v1', clientOrderId: 'c1' });
      const accepted = acknowledgeSend(removed, 'a1', { readAfter: 2, accepted: true });
      // the venue may not have applied it: 59,000 still bounds the whole position, with its row or without (while
      // pending and no row shows either terms, each layer counts on its own: the documented brief double count)
      expect(read(removed)).toBeCloseTo(whole + addedLong(59_900, 0.02, 59_000), 4);
      for (const [at, orders] of [
        [removed, [row]],
        [accepted, []],
        [accepted, [row]],
      ] as const) {
        expect(read(at, [...orders])).toBeCloseTo(whole, 4);
      }
      expect(read(releaseNotSent(removed, 'a1'))).toBeCloseTo(whole, 4);
    });

    it('open: entries with attached stops never take the venue past the max loss, per order or with any bracket on the whole position', () => {
      // An open position (long or short) with a full stop. Limit entries are gated in cap mode, riding the
      // position's stop or with their own attached stop (nearer or farther), sent and reserved with the bracket the
      // outcome names (null when riding). Rows show with or without their `stopLoss`; acks bind venue ids; a reload
      // rebuilds the ledger from the rows (rows report the attached stop, the open premise). Amends move or remove an
      // entry's bracket through `decideEntryStopAmend` (applied at once, later or never; accepted, timed out or
      // refused), the trader tightens the position's stop, and market adds are gated beside the entries. The venue
      // truth is the worse of per-order stops and whole-position stops (the last bracket to fill replaces the
      // position's stop, and a flattened trade keeps no stop), over every set of entries the trader may cancel: after
      // every step it must fit the max loss, and the gate's book must count at least it, or no bound when it has none.
      // Round 15: on half the runs the venue's rows never report the attached stop, so a reload leaves every entry's
      // stop unknown; another device places entries this one never reserved; the host folds every bracket into the
      // record, which some reads cannot see. With the record unreadable the gate must refuse every opening instead.
      // Round 16: a take profit or reduce-only close may flatten the position at any point of the walk (before it,
      // or after any fill or stop), closing every open lot at the market and taking the position's stop and every
      // filled entry's bracket with it; resting entries keep their own. On some runs the host cannot attach a stop
      // to a resting order, so a resting entry without its own must refuse while a market add still rides.
      const RUNS = 3_000;
      const BUFFER = 0.0005;
      const FEE = 0.0005;
      const stats = {
        admitted: 0,
        admittedRiding: 0,
        admittedFarther: 0,
        refusedBeyond: 0,
        wholeWorse: 0,
        unbounded: 0,
        reloads: 0,
        amends: 0,
        amendsRefused: 0,
        marketAdmitted: 0,
        marketFarther: 0,
        tightened: 0,
        tighteningRefused: 0,
        tighteningRefusedLoss: 0,
        elsewhere: 0,
        unreportedReloads: 0,
        unknownPriced: 0,
        unknownRefused: 0,
        flattenedWorse: 0,
        restingRefused: 0,
        marketRiding: 0,
      };
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(run + 1_400_001);
        const pick = (n: number) => Math.floor(random() * n);
        const isLong = random() < 0.5;
        const side = isLong ? LONG : SHORT;
        const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
        // long-space prices map to the side: stops on integers, entries on halves, so nothing ties
        const at = (x: number) => (isLong ? x : 120_000 - x);
        /** `a` is reached after `b` as price walks toward the stops. */
        const after = (a: number, b: number) => (isLong ? a < b : a > b);
        const exitAt = (stop: number) => stop * (isLong ? 1 - BUFFER : 1 + BUFFER);
        const lotLoss = (size: number, entry: number, exit: number) => size * (isLong ? entry - exit : exit - entry);
        let stop = at(59_000 + pick(900));
        const heldSize = (5 + pick(60)) * 0.001;
        // the venue's rows report the attached stop on half the runs
        const reports = random() < 0.5;
        // the host attaches a stop to a resting order on most runs
        const attaches = random() < 0.7;
        // the host's durable record of every bracket; some reads cannot see it
        let record = stop;
        let recordUnread = false;
        const fold = (bracket: number | null | undefined) => {
          if (typeof bracket === 'number' && after(bracket, record)) record = bracket;
        };
        type Entry = {
          id: string;
          price: number;
          size: number;
          venue: number | null;
          shown: boolean;
          row: boolean;
          clientId: boolean;
          acked: boolean;
          /** This host knows the entry's stop: it sent it, or a row reported it. */
          hostKnows: boolean;
          pending: { amendId: string; bracket: number | null; applied: boolean }[];
        };
        const entries: Entry[] = [];
        let state = NO_RESERVATIONS;
        let amendCount = 0;
        const rows = () =>
          entries.flatMap((e) =>
            e.row
              ? [
                  limitEntry(side, e.price, e.size, {
                    id: `v-${e.id}`,
                    clientOrderId: e.clientId ? e.id : undefined,
                    ...(reports && e.shown && e.venue !== null ? { stopLoss: e.venue } : {}),
                  }),
                ]
              : [],
          );
        const book = () =>
          enforcedRiskBook({
            positions: [openPosition(side, heldSize, 60_000)],
            orders: [stopOrder(side, stop, 0, { id: 'stop' }), ...rows()],
            plannedStops: isLong ? { long: stop } : { short: stop },
            farthestBrackets: recordUnread ? {} : isLong ? { long: record } : { short: record },
            attachedStopOnResting: attaches,
          });
        const gated = () => withReservations(book(), state, ACCOUNT, SYMBOL);
        type Lot = { price: number; size: number; bracket: number | null };
        /**
         * Per order: each bracket closes its own lot, the full stop everything, once. With `flattenAfter`, a take profit
         * or close flattens the position after that many fills and stops, at the market: the full stop and every
         * filled lot's bracket go with it.
         */
        const perOrder = (atOnce: Lot | undefined, resting: Lot[], flattenAfter?: number) => {
          let total = 0;
          let events = 0;
          let market = 60_000;
          const held: { size: number; price: number; own: number | null; entered: boolean }[] = [
            { size: heldSize, price: 60_000, own: null, entered: false },
          ];
          if (atOnce) held.push({ ...atOnce, own: atOnce.bracket, entered: true });
          let full: number | undefined = stop;
          const queue = [...resting].sort((a, b) => (isLong ? b.price - a.price : a.price - b.price));
          const close = (lot: (typeof held)[number], price: number) => {
            const exit = exitAt(price);
            total +=
              lotLoss(lot.size, lot.price, exit) +
              FEE * lot.size * exit +
              (lot.entered ? FEE * lot.size * lot.price : 0);
          };
          for (;;) {
            if (events++ === flattenAfter) {
              for (const lot of held.splice(0)) close(lot, market);
              full = undefined;
            }
            const next = queue[0];
            const stops = [
              ...(full === undefined ? [] : [full]),
              ...held.flatMap((l) => (l.own === null ? [] : [l.own])),
            ];
            const nearest = stops.length > 0 ? stops.reduce((a, b) => (after(a, b) ? b : a)) : undefined;
            if (next && (nearest === undefined || !after(next.price, nearest))) {
              queue.shift();
              held.push({ size: next.size, price: next.price, own: next.bracket, entered: true });
              market = next.price;
              continue;
            }
            if (nearest === undefined) break;
            market = nearest;
            if (full !== undefined && nearest === full) {
              for (const lot of held.splice(0)) close(lot, full);
              full = undefined;
            } else {
              for (const lot of held.filter((l) => l.own === nearest)) close(lot, nearest);
              held.splice(0, held.length, ...held.filter((l) => l.own !== nearest));
            }
          }
          return held.length > 0 ? Infinity : total;
        };
        /** Whole-position: each filled bracket replaces the position's stop; a flattened trade keeps none. */
        const wholePosition = (atOnce: Lot | undefined, resting: Lot[], flattenAfter?: number) => {
          let total = 0;
          let events = 0;
          let market = 60_000;
          let open: { size: number; price: number; entered: boolean }[] = [
            { size: heldSize, price: 60_000, entered: false },
          ];
          let governing: number | undefined = stop;
          if (atOnce) {
            open.push({ ...atOnce, entered: true });
            if (atOnce.bracket !== null) governing = atOnce.bracket;
          }
          const flatten = (price: number) => {
            const exit = exitAt(price);
            for (const lot of open) {
              total +=
                lotLoss(lot.size, lot.price, exit) +
                FEE * lot.size * exit +
                (lot.entered ? FEE * lot.size * lot.price : 0);
            }
            open = [];
            governing = undefined;
          };
          const closeAtMarket = () => {
            if (events++ === flattenAfter) flatten(market);
          };
          for (const next of [...resting].sort((a, b) => (isLong ? b.price - a.price : a.price - b.price))) {
            closeAtMarket();
            if (governing !== undefined && after(next.price, governing)) {
              market = governing;
              flatten(governing);
              closeAtMarket();
            }
            // filled with nothing to close it: the trader may cancel whatever would have brought a stop later
            if (governing === undefined && next.bracket === null) return Infinity;
            open.push({ size: next.size, price: next.price, entered: true });
            market = next.price;
            if (next.bracket !== null) governing = next.bracket;
          }
          closeAtMarket();
          if (governing !== undefined) flatten(governing);
          return open.length > 0 ? Infinity : total;
        };
        const trueLoss = (atOnce?: Lot) => {
          const lots = entries.map((e) => ({ price: e.price, size: e.size, bracket: e.venue }));
          let worst = 0;
          let wholeWorse = false;
          let flattenedWorse = false;
          for (let mask = 0; mask < 1 << lots.length; mask++) {
            const kept = lots.filter((_, i) => mask & (1 << i));
            const p = perOrder(atOnce, kept);
            const w = wholePosition(atOnce, kept);
            if (w > p + 1e-9) wholeWorse = true;
            worst = Math.max(worst, p, w);
            // a take profit or close may flatten the position first, at any point of the walk
            for (let at = 0; at <= 2 * kept.length + 1 && worst !== Infinity; at++) {
              const flattened = Math.max(perOrder(atOnce, kept, at), wholePosition(atOnce, kept, at));
              if (flattened > Math.max(p, w) + 1e-9) flattenedWorse = true;
              worst = Math.max(worst, flattened);
            }
            if (worst === Infinity) break;
          }
          if (wholeWorse) stats.wholeWorse++;
          if (flattenedWorse) stats.flattenedWorse++;
          return worst;
        };
        const fail = (what: string) =>
          new Error(`run ${run}: ${what}: ${JSON.stringify({ isLong, stop, heldSize, entries, state })}`);
        const check = () => {
          const truth = trueLoss();
          const budget = readEnforcedRiskBudget(gated(), side);
          if (budget === null) {
            // only an unknown stop with no readable record may blind the gate, and then every opening refuses
            const refused = decide(gated(), {
              side: entrySide,
              legs: [{ price: 60_000, nativeSize: 0.001, marketFilled: true }],
              attachedStop: at(59_990),
            });
            if (!(refused.kind === 'refuse' && refused.reason === 'unknownBracket' && recordUnread)) {
              throw fail(`no budget, yet the gate decides ${JSON.stringify(refused)}`);
            }
            stats.unknownRefused++;
            if (truth !== Infinity && truth > 100 + 1e-6) throw fail(`the venue risks ${truth}`);
            return;
          }
          const counted = budget.committedLoss;
          if (entries.some((e) => e.row && !e.hostKnows)) stats.unknownPriced++;
          if (truth === Infinity) {
            stats.unbounded++;
            if (counted !== Infinity) throw fail(`the venue has no bound, yet the gate counts ${counted}`);
            return;
          }
          if (truth > 100 + 1e-6) throw fail(`the venue risks ${truth}`);
          if (counted === undefined || counted < truth - 1e-5 * (1 + entries.length)) {
            throw fail(`the gate counts ${counted}, true ${truth}`);
          }
        };
        const bracketNear = (price: number) =>
          at(57_500 + pick(Math.max(1, Math.floor(isLong ? price : 120_000 - price) - 57_500)));
        const actions: (() => void)[] = [
          // a limit entry, riding or with its own stop
          () => {
            if (entries.length >= 6) return;
            state = reserveRestingEntries(state, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            const price = at(58_500 + pick(1_499) + 0.5);
            const attachedStop = random() < 0.35 ? undefined : bracketNear(price);
            const candidate = {
              side: entrySide,
              legs: [{ price, nativeSize: (1 + pick(40)) * 0.001, marketFilled: false }],
              ...(attachedStop === undefined ? {} : { attachedStop }),
            };
            const outcome = enforceOpeningRisk(gated(), candidate, 'cap');
            if (!outcome.send) {
              if (outcome.decision.kind === 'refuse' && outcome.decision.reason === 'beyondLastStop')
                stats.refusedBeyond++;
              if (outcome.decision.kind === 'refuse' && outcome.decision.reason === 'restingNeedsStop') {
                if (attaches || attachedStop !== undefined) throw fail(`refused restingNeedsStop with ${attachedStop}`);
                stats.restingRefused++;
              }
              return;
            }
            const bracket = outcome.sends[0].bracketStop;
            // a resting entry always carries a stop of its own: its attached one, or the farthest it was priced at
            if (attachedStop !== undefined) expect(bracket).toBe(attachedStop);
            else if (!attaches || typeof bracket !== 'number' || after(stop, bracket)) {
              throw fail(`a resting rider was sent with ${bracket}`);
            }
            fold(bracket);
            const id = `c${entries.length}`;
            const clientId = random() < 0.8;
            entries.push({
              id,
              price,
              size: outcome.nativeSize,
              venue: bracket ?? null,
              shown: random() < 0.6,
              row: false,
              clientId,
              acked: false,
              hostKnows: true,
              pending: [],
            });
            state = reserveSend(
              state,
              send(id, outcome.nativeSize, {
                side: entrySide,
                clientIds: clientId ? [id] : [],
                price,
                marketFilled: false,
                bracketStop: bracket ?? null,
              }),
            );
            stats.admitted++;
            if (attachedStop === undefined) stats.admittedRiding++;
            else if (after(bracket as number, stop)) stats.admittedFarther++;
          },
          () => {
            const e = entries[pick(entries.length)];
            if (e) e.row = true;
          },
          () => {
            const e = entries.find((o) => !o.acked);
            if (!e) return;
            e.acked = true;
            state = acknowledgeSend(state, e.id, { venueOrderIds: [`v-${e.id}`], readAfter: 1 });
          },
          // a reload: pending amends apply now or never; where rows report the attached stop the host reads it,
          // and where they do not every entry's stop is unknown from here
          () => {
            for (const e of entries) {
              for (const a of e.pending) if (a.applied || random() < 0.5) e.venue = a.bracket;
              e.pending = [];
              e.row = true;
              e.shown = true;
              e.hostKnows = reports;
            }
            state = reserveRestingEntries(NO_RESERVATIONS, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            stats.reloads++;
            if (!reports) stats.unreportedReloads++;
          },
          // another device places an entry, gated on the same book: this one never reserved it, and on a venue
          // whose rows do not report the attached stop it cannot read its stop; the record holds its bracket
          () => {
            if (entries.length >= 6) return;
            const price = at(58_500 + pick(1_499) + 0.5);
            const attachedStop = random() < 0.35 ? undefined : bracketNear(price);
            const outcome = enforceOpeningRisk(
              gated(),
              {
                side: entrySide,
                legs: [{ price, nativeSize: (1 + pick(40)) * 0.001, marketFilled: false }],
                ...(attachedStop === undefined ? {} : { attachedStop }),
              },
              'cap',
            );
            if (!outcome.send) return;
            const bracket = outcome.sends[0].bracketStop ?? null;
            fold(bracket);
            entries.push({
              id: `e${entries.length}`,
              price,
              size: outcome.nativeSize,
              venue: bracket,
              shown: true,
              row: true,
              clientId: false,
              acked: true,
              hostKnows: reports,
              pending: [],
            });
            stats.elsewhere++;
          },
          // an amend moves an entry's bracket, or rarely removes it
          () => {
            const amendable = entries.filter((o) => o.row);
            const e = amendable[pick(amendable.length)];
            if (!e) return;
            const current = e.pending.length > 0 ? e.pending[e.pending.length - 1].bracket : e.venue;
            const bracket = random() < 0.1 ? null : bracketNear(e.price);
            const amendId = `a${amendCount++}`;
            state = reserveRestingEntries(state, book(), ACCOUNT, SYMBOL, { at: 0, hedged: false });
            const unamendedBook = withReservations(book(), state, ACCOUNT, SYMBOL);
            // the host folds the amend's bracket into the record before deciding (taking it back if refused) or only
            // once it sends it (review B B1: the gate must not need it first)
            const recordBefore = record;
            const foldFirst = random() < 0.5;
            if (foldFirst) fold(bracket);
            state = reserveAmend(state, {
              amendId,
              venueOrderId: `v-${e.id}`,
              clientOrderId: e.clientId ? e.id : undefined,
              account: ACCOUNT,
              symbol: SYMBOL,
              side: entrySide,
              leg: 'net',
              price: e.price,
              marketFilled: false,
              nativeFilled: 0,
              nativeRemaining: e.size,
              bracketStop: bracket,
            });
            stats.amends++;
            const decision = decideEntryStopAmend(unamendedBook, gated(), side, {
              fromStop: e.hostKnows ? (current ?? undefined) : undefined,
              toStop: bracket,
            });
            if (decision.kind !== 'allow') {
              state = releaseNotSent(state, amendId);
              record = recordBefore;
              stats.amendsRefused++;
              return;
            }
            if (!foldFirst) fold(bracket);
            const applied = random() < 0.5;
            if (applied) {
              for (const a of e.pending) a.applied = true;
              e.venue = bracket;
            }
            e.pending.push({ amendId, bracket, applied });
            if (random() < 0.5) e.shown = true;
          },
          // the oldest pending amend is answered: accepted, timed out or refused
          () => {
            const e = entries.find((o) => o.pending.length > 0);
            if (!e) return;
            const [amend] = e.pending.splice(0, 1);
            const roll = random();
            if (!amend.applied && roll < 0.5) {
              state = releaseNotSent(state, amend.amendId);
              return;
            }
            const accepted = amend.applied ? roll < 0.6 : roll < 0.75;
            if (accepted && !amend.applied && !e.pending.some((a) => a.applied)) e.venue = amend.bracket;
            state = acknowledgeSend(state, amend.amendId, { readAfter: 1, ...(accepted ? { accepted: true } : {}) });
          },
          // the trader tightens the position's stop: closer passes unless it may strand an entry whose stop the gate
          // cannot read (TEAL-485), or the record is unreadable, or it may take the venue past the max loss and the
          // floor under its loss before (round 5: the gate's count before may read the venue high)
          () => {
            const next = isLong ? Math.min(59_990, stop + 1 + pick(300)) : Math.max(60_010, stop - 1 - pick(300));
            // already at the market's edge: an edit to the same price moves nothing
            if (next === stop) return;
            // the host decides on its book with the reservations, as for openings
            const edit = editStop(gated(), side, 'stop', next, 'refuse');
            if (edit.kind === 'refuse' && edit.reason === 'unknownBracket' && recordUnread) return;
            if (edit.kind === 'refuse' && edit.reason === 'beyondLastStop') {
              // it names what to cancel: here a row or reservation whose stop the gate cannot read
              if (!edit.unknownBracketEntries?.length)
                throw fail(`tightening refused: ${JSON.stringify(edit)} to ${next}`);
              stats.tighteningRefused++;
              return;
            }
            if (edit.kind === 'refuse' && edit.reason === 'exceedsMaxLoss') {
              stats.tighteningRefusedLoss++;
              return;
            }
            if (edit.kind !== 'allow') throw fail(`tightening refused: ${JSON.stringify(edit)} to ${next}`);
            stop = next;
            stats.tightened++;
          },
          // a market add beside the entries, riding or with its own stop: gated, never kept
          () => {
            const attachedStop = random() < 0.4 ? undefined : at(57_500 + pick(2_499));
            const outcome = enforceOpeningRisk(
              gated(),
              {
                side: entrySide,
                legs: [{ price: 60_000, nativeSize: (1 + pick(40)) * 0.001, marketFilled: true }],
                ...(attachedStop === undefined ? {} : { attachedStop }),
              },
              'cap',
            );
            if (!outcome.send) return;
            const bracket = outcome.sends[0].bracketStop ?? null;
            if (attachedStop === undefined && bracket !== null) throw fail(`a market rider was sent with ${bracket}`);
            if (attachedStop === undefined) stats.marketRiding++;
            const lot = { price: 60_000 * (isLong ? 1 + BUFFER : 1 - BUFFER), size: outcome.nativeSize, bracket };
            const truth = trueLoss(lot);
            if (truth > 100 + 1e-6) throw fail(`a market add of ${outcome.nativeSize} at ${bracket} risks ${truth}`);
            stats.marketAdmitted++;
            if (bracket !== null && after(bracket, stop)) stats.marketFarther++;
          },
        ];
        const weights = [3, 1.5, 1, 0.4, 0.8, 1.5, 1, 0.6, 1.2];
        const total = weights.reduce((t, w) => t + w, 0);
        // the held position itself must fit, or nothing is ever admitted
        if (wholePosition(undefined, []) > 100) continue;
        for (let step = 0; step < 16; step++) {
          recordUnread = random() < 0.1;
          let roll = random() * total;
          actions[weights.findIndex((w) => (roll -= w) < 0)]();
          check();
        }
      }
      // an entry whose stop is unknown may flatten the trade at its fill, so fewer riding entries below one fit
      expect(stats.admitted).toBeGreaterThan(RUNS * 0.9);
      expect(stats.admittedRiding).toBeGreaterThan(RUNS / 6);
      expect(stats.admittedFarther).toBeGreaterThan(RUNS / 4);
      expect(stats.refusedBeyond).toBeGreaterThan(RUNS / 20);
      expect(stats.wholeWorse).toBeGreaterThan(RUNS);
      // round 16: no resting entry is left without a stop of its own, so the venue always has a bound
      expect(stats.unbounded).toBe(0);
      expect(stats.reloads).toBeGreaterThan(RUNS / 5);
      expect(stats.amends).toBeGreaterThan(RUNS / 2);
      expect(stats.amendsRefused).toBeGreaterThan(RUNS / 20);
      expect(stats.marketAdmitted).toBeGreaterThan(RUNS / 2);
      expect(stats.marketFarther).toBeGreaterThan(RUNS / 10);
      expect(stats.tightened).toBeGreaterThan(RUNS / 2);
      // only a tightening that strands an entry anew refuses (review A B2)
      expect(stats.tighteningRefused).toBeGreaterThan(RUNS / 100);
      expect(stats.elsewhere).toBeGreaterThan(RUNS / 4);
      expect(stats.unreportedReloads).toBeGreaterThan(RUNS / 10);
      expect(stats.unknownPriced).toBeGreaterThan(RUNS);
      expect(stats.unknownRefused).toBeGreaterThan(RUNS / 10);
      expect(stats.flattenedWorse).toBeGreaterThan(RUNS / 10);
      expect(stats.restingRefused).toBeGreaterThan(RUNS / 20);
      expect(stats.marketRiding).toBeGreaterThan(RUNS / 10);
    }, 900_000);

    it("decideEntryStopAmend: open, moving a resting entry's bracket farther is priced on the whole position", () => {
      const base = acknowledgeSend(
        reserveSend(NO_RESERVATIONS, send('c1', 0.02, { price: 59_900, marketFilled: false, bracketStop: 59_700 })),
        'c1',
        { venueOrderIds: ['v1'], readAfter: 1 },
      );
      const amended = (bracketStop: number | null) => reserveAmend(base, amendOf('a1', 59_900, 0.02, { bracketStop }));
      const decideAmend = (toStop: number | null) =>
        decideEntryStopAmend(
          withReservations(longBook(), base, ACCOUNT, SYMBOL),
          withReservations(longBook(), amended(toStop), ACCOUNT, SYMBOL),
          LONG,
          { fromStop: 59_700, toStop },
        );
      // per order this entry alone risks about 5 at 59,000; the whole position there risks about 127
      expect(decideAmend(59_000)).toMatchObject({ kind: 'refuse', reason: 'exceedsMaxLoss' });
      expect(decideAmend(59_650)).toEqual({ kind: 'allow' });
      expect(decideAmend(59_750)).toEqual({ kind: 'allow' });
    });

    describe('review round 15: open, an entry whose stop is unknown prices at the record', () => {
      const unknownRow = (extra: Partial<Order> = {}) => limitEntry(LONG, 59_900, 0.05, { id: 'u1', ...extra });
      const named = { orderId: 'u1', side: OrderSide.Buy, price: 59_900, nativeSize: 0.05 };
      const why =
        'The resting entry buy 0.05 at 59900 has no stop loss this app can read, so its risk cannot be measured. Cancel it.';

      it('lead gap: beside an open position, an entry whose rows never report its farther stop prices the whole position at the record', () => {
        // this venue's rows never report the attached stop; the entry was sent with 59,000, which the venue applies to
        // the whole position once it fills. Read as riding the position's 59,800 it counted about 120 too little.
        const book = longBook({ ...wideMax, orders: [unknownRow()], farthestBrackets: { long: 59_000 } });
        const venue = heldLong(60_000, 0.1, 59_000) + addedLong(59_900, 0.05, 59_000);
        const riding = heldLong(60_000, 0.1, 59_800) + addedLong(59_900, 0.05, 59_800);
        expect(venue - riding).toBeGreaterThan(100);
        expect(readEnforcedRiskBudget(book, LONG)?.committedLoss).toBeCloseTo(venue, 4);
        expect(committed(decide(book, marketBuy(60_000, 0.01)))).toBeCloseTo(
          venue + addedLong(MARKET_BUY, 0.01, 59_000),
          4,
        );
        // at the default $100 that trade is over-risked: every opening refuses, reducing passes
        const tight = longBook({ orders: [unknownRow()], farthestBrackets: { long: 59_000 } });
        expect(decide(tight, marketBuy(60_000, 0.001))).toMatchObject({ kind: 'refuse', reason: 'overRisked' });
        expect(decide(tight, marketSell(60_000, 0.1, { reduceOnly: true }))).toMatchObject({ kind: 'allow' });
        expect(decide(tight, marketSell(60_000, 0.1, { closesPosition: true }))).toMatchObject({ kind: 'allow' });
        // the short mirror
        const short = shortBook({
          ...wideMax,
          orders: [limitEntry(SHORT, 60_100, 0.05, { id: 'u2' })],
          farthestBrackets: { short: 61_000 },
        });
        expect(readEnforcedRiskBudget(short, SHORT)?.committedLoss).toBeCloseTo(
          heldShort(60_000, 0.1, 61_000) + addedShort(60_100, 0.05, 61_000),
          4,
        );
      });

      it('a record nearer than the position stop widens nothing, and a reservation or row stop makes the entry known again', () => {
        const near = longBook({ ...wideMax, orders: [unknownRow()], farthestBrackets: { long: 59_850 } });
        expect(readEnforcedRiskBudget(near, LONG)?.committedLoss).toBeCloseTo(
          heldLong(60_000, 0.1, 59_800) + addedLong(59_900, 0.05, 59_800),
          4,
        );
        // its row showing 59,700 prices it there, whatever the record holds
        const shown = longBook({
          ...wideMax,
          orders: [unknownRow({ stopLoss: 59_700 })],
          farthestBrackets: { long: 59_000 },
        });
        expect(readEnforcedRiskBudget(shown, LONG)?.committedLoss).toBeCloseTo(
          heldLong(60_000, 0.1, 59_700) + addedLong(59_900, 0.05, 59_700),
          4,
        );
      });

      it('with no record for the side it refuses every opening, naming the entry to cancel', () => {
        const book = longBook({ ...wideMax, orders: [unknownRow()] });
        for (const candidate of [
          marketBuy(60_000, 0.01),
          limitBuy(59_950, 0.01),
          marketBuy(60_000, 0.01, { attachedStop: 59_500 }),
        ]) {
          for (const mode of ['cap', 'refuse'] as const) {
            expect(enforceOpeningRisk(book, candidate, mode)).toEqual({
              send: false,
              decision: {
                kind: 'refuse',
                reason: 'unknownBracket',
                reducingSize: 0,
                openingSize: 0.01,
                unknownBracketEntries: [named],
              },
              messageInfo: expect.any(Object),
              message: `Not sent. ${why}`,
            });
          }
        }
        expect(readEnforcedRiskBudget(book, LONG)).toBeNull();
        // reducing always passes
        expect(enforceOpeningRisk(book, marketSell(60_000, 0.1, { reduceOnly: true }), 'refuse')).toMatchObject({
          send: true,
          sends: [{ nativeSize: 0.1, reduceOnly: true }],
        });
        expect(decide(book, marketSell(60_000, 0.1, { closesPosition: true }))).toMatchObject({ kind: 'allow' });
        // a stop loss on the entry, or cancelling it, unblocks
        expect(
          decide(longBook({ ...wideMax, orders: [unknownRow({ stopLoss: 59_700 })] }), marketBuy(60_000, 0.01)).kind,
        ).toBe('fits');
        expect(decide(longBook(wideMax), marketBuy(60_000, 0.01)).kind).toBe('fits');
        // a hedge leg's unknown entry blocks only its own leg
        const hedged = { positionMode: PositionMode.Hedged };
        const hedgeBook = enforcedRiskBook({
          ...wideMax,
          positions: [
            openPosition(LONG, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
            openPosition(SHORT, 0.1, 60_000, LINEAR_BTCUSDT, hedged),
          ],
          orders: [
            stopOrder(LONG, 59_800, 0, { id: 'long-stop', positionSide: LONG } as Partial<Order>),
            stopOrder(SHORT, 60_200, 0, { id: 'short-stop', positionSide: SHORT } as Partial<Order>),
            limitEntry(SHORT, 60_100, 0.05, { id: 'u2' }),
          ],
        });
        expect(decide(hedgeBook, marketSell(60_000, 0.01, { positionSide: SHORT }))).toMatchObject({
          reason: 'unknownBracket',
        });
        expect(decide(hedgeBook, marketBuy(60_000, 0.01, { positionSide: LONG })).kind).toBe('fits');
      });

      it('flat, the same refusal gives the same guidance, and several entries are all named', () => {
        const flat = enforcedRiskBook({
          plannedStops: { long: 59_000 },
          farthestBrackets: {},
          orders: [unknownRow({ amount: 0.02, remaining: 0.02 })],
        });
        expect(enforceOpeningRisk(flat, marketBuy(60_000, 0.01), 'refuse')).toMatchObject({
          send: false,
          decision: { reason: 'unknownBracket', unknownBracketEntries: [{ ...named, nativeSize: 0.02 }] },
          messageInfo: expect.any(Object),
          message:
            'Not sent. The resting entry buy 0.02 at 59900 has no stop loss this app can read, so its risk cannot be measured. Cancel it.',
        });
        // a running TWAP the order list cannot show is named by its algo id
        const twap: EnforcedRiskWorkingEntry = {
          side: OrderSide.Buy,
          id: 'twap-1',
          price: 59_800,
          nativeSize: 0.03,
          marketFilled: false,
        };
        const several = longBook({ ...wideMax, orders: [unknownRow()], extraEntries: [twap] });
        expect(enforceOpeningRisk(several, marketBuy(60_000, 0.01), 'refuse')).toMatchObject({
          send: false,
          decision: {
            reason: 'unknownBracket',
            unknownBracketEntries: [named, { orderId: 'twap-1', side: OrderSide.Buy, price: 59_800, nativeSize: 0.03 }],
          },
          messageInfo: expect.any(Object),
          message:
            'Not sent. The resting entries buy 0.05 at 59900 and buy 0.03 at 59800 have no stop loss this app can read, so their risk cannot be measured. Cancel them.',
        });
        expect(unknownBracketMessage()).toBe(
          "A resting entry's stop loss cannot be read, so its risk cannot be measured. Cancel that entry.",
        );
        // a flip's opening part says so too, and that the close goes through
        const flipBook = enforcedRiskBook({
          positions: [openPosition(SHORT, 0.1, 60_000)],
          orders: [stopOrder(SHORT, 60_200, 0, { id: 'stop' }), unknownRow()],
          plannedStops: { long: 59_000 },
          farthestBrackets: {},
        });
        expect(enforceOpeningRisk(flipBook, marketBuy(60_000, 0.12), 'refuse')).toMatchObject({
          send: false,
          messageInfo: expect.any(Object),
          message: `Not sent: this order would flip the position, and its opening part is refused. ${why} A reduce-only close of the existing position goes through.`,
        });
      });

      it('a stop edit or entry stop amend refused for an unknown stop says which entry to fix', () => {
        const book = longBook({ ...wideMax, orders: [unknownRow()] });
        // TEAL-485: with an entry on the side, closer is modelled too, so the same gap refuses it where it crosses that
        // entry; short of it, a stop moved closer is admitted whatever the data (rule B)
        expect(editStop(book, LONG, 'stop', 59_700, 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved farther. ${why}`,
          unknownBracketEntries: [named],
        });
        expect(editStop(book, LONG, 'stop', 59_850, 'refuse')).toEqual({ kind: 'allow' });
        expect(editStop(book, LONG, 'stop', 59_950, 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Stop not moved. ${why}`,
          unknownBracketEntries: [named],
        });
        const amendBook = (stopLoss: number) =>
          longBook({ ...wideMax, orders: [unknownRow(), limitEntry(LONG, 59_950, 0.01, { id: 'v1', stopLoss })] });
        expect(
          decideEntryStopAmend(amendBook(59_700), amendBook(59_500), LONG, { fromStop: 59_700, toStop: 59_500 }),
        ).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Entry's stop loss not moved farther. ${why} Moving it closer still works.`,
          unknownBracketEntries: [named],
        });
        expect(
          decideEntryStopAmend(amendBook(59_700), amendBook(59_750), LONG, { fromStop: 59_700, toStop: 59_750 }),
        ).toEqual({
          kind: 'refuse',
          reason: 'unknownBracket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message: `Entry's stop loss not moved. ${why}`,
          unknownBracketEntries: [named],
        });
      });

      it('an amend removing a stop nobody read keeps it priced at the record, pending or answered', () => {
        // reloaded on a venue whose rows never report the attached stop, the entry's stop is unknown; the venue may
        // never apply the removal, and lots it filled before may carry the old stop either way
        const row = unknownRow({ id: 'v1' });
        const reloaded = reserveRestingEntries(NO_RESERVATIONS, longBook({ orders: [row] }), ACCOUNT, SYMBOL, {
          at: 1,
          hedged: false,
        });
        const removed = reserveAmend(reloaded, amendOf('a1', 59_900, 0.05, { bracketStop: null }));
        const whole = heldLong(60_000, 0.1, 59_000) + addedLong(59_900, 0.05, 59_000);
        for (const [name, state] of Object.entries({
          pending: removed,
          accepted: acknowledgeSend(removed, 'a1', { readAfter: 2, accepted: true }),
          'timed out': acknowledgeSend(removed, 'a1', { readAfter: 2 }),
        })) {
          const book = (farthestBrackets: EnforcedRiskBook['farthestBrackets']) =>
            withReservations(longBook({ ...wideMax, orders: [row], farthestBrackets }), state, ACCOUNT, SYMBOL);
          expect(readEnforcedRiskBudget(book({ long: 59_000 }), LONG)?.committedLoss, name).toBeCloseTo(whole, 4);
          expect(decide(book({}), marketBuy(60_000, 0.01)), name).toMatchObject({ reason: 'unknownBracket' });
        }
      });

      it('its stop may also be nearer: an entry riding the position that fills after it is beyond the last stop', () => {
        // its unread stop may be 59,850: filled at 59,900 it replaces the position's stop and closes everything at
        // 59,850, and a riding buy at 59,500 then opens with nothing to close it
        const book = enforcedRiskBook({
          ...wideMax,
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [stopOrder(LONG, 59_000, 0, { id: 'stop' }), limitEntry(LONG, 59_900, 0.01, { id: 'u1' })],
          farthestBrackets: { long: 59_000 },
        });
        // round 16: a resting rider carries the farthest stop it is priced at (the record, 59,000), so it is priced;
        // where the host cannot attach one it needs its own
        expect(enforceOpeningRisk(book, limitBuy(59_500, 0.01), 'refuse')).toMatchObject({
          send: true,
          sends: [{ bracketStop: 59_000 }],
        });
        expect(decide({ ...book, attachedStopOnResting: false }, limitBuy(59_500, 0.01))).toMatchObject({
          reason: 'restingNeedsStop',
        });
        // with its own stop, filling first, or at the market, the add is priced
        expect(decide(book, limitBuy(59_500, 0.01, { attachedStop: 59_400 })).kind).toBe('fits');
        expect(decide(book, limitBuy(59_950, 0.01)).kind).toBe('fits');
        expect(decide(book, marketBuy(60_000, 0.01)).kind).toBe('fits');
        // a riding entry already resting after it leaves the trade unbounded
        const both = enforcedRiskBook({
          ...wideMax,
          positions: [openPosition(LONG, 0.1, 60_000)],
          orders: [
            stopOrder(LONG, 59_000, 0, { id: 'stop' }),
            limitEntry(LONG, 59_900, 0.01, { id: 'u1' }),
            limitEntry(LONG, 59_500, 0.01, { id: 'u2' }),
          ],
          farthestBrackets: { long: 59_000 },
        });
        expect(readEnforcedRiskBudget(both, LONG)).toMatchObject({ committedLoss: Infinity, entriesBeyondLastStop: 1 });
      });
    });
  });
});

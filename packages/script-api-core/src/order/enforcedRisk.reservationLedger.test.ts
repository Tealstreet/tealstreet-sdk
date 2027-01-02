import { describe, expect, it } from 'vitest';
import { OrderSide, OrderStatus, OrderType, PositionMode } from '@tealstreet/safe-cex/src/types';
import { isWorkingOpeningOrder, readEnforcedRiskBudget } from './enforcedRisk';
import { enforcedRiskBook, LINEAR_BTCUSDT, limitEntry, openPosition, stopOrder } from './enforcedRisk.fixtures';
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
  type ReservationAmend,
  type ReservationLeg,
  type ReservationVenueRead,
} from './enforcedRiskReservations';
import { LONG, SHORT, seededRandom, ACCOUNT, SYMBOL, send, restingId, held } from './enforcedRisk.testHelpers';

describe('reservations: every admitted opening send (§4.4)', () => {
  // Each seed's runs are split between two cases, alternate runs each, so every case is a sample of the whole.
  const ledgerCensus = new Map<number, { parts: Set<number>; stats: Record<string, number> }>();

  it.each([1, 20_000_001].flatMap((seed) => [0, 1].map((part) => [seed, part + 1] as const)))(
    'never undercounts concurrent opening sends, over random fills, closes, amends, cancels, reads and evidence order (seed %i, part %i of 2)',
    { timeout: 600_000, meta: { testBudget: { runsEnv: 'RISK_LEDGER_RUNS', reason: 'Full concurrent reservation-ledger sweep.' } } },
    (seed, part) => {
      // A venue simulator in one-way or hedge mode: 2-5 overlapping opening sends on either side, each placed,
      // refused or silently lost. Placed ones fill in random chunks and may be cancelled or amended (several
      // amends in flight, by venue id before the ack included). Reduce-only closes and stop or take-profit
      // fills trim the position at any time, idle stretches with nothing held included. The page hears fills
      // in any order (some never; a close before any frame that holds it), the store position lands any later
      // prefix of the executions, rows appear, go stale or vanish, venue reads are issued at random times
      // (some without the leg's position) and land later, and the trader clears finished sends, whether or
      // not their fills were heard or landed. Some runs trade 1e-10 lots. Orders resting before the ledger started may show
      // fills the store has not landed yet. Amends move toward or away from the market, and an amend of an order
      // no reservation holds reserves its resting row first. Some entries are conditional, and their amends can
      // drag the trigger past the stop. Some runs stall: amends are lost, rows vanish and fill events go missing.
      // In some one-way runs unsized reduce-only closes go out, their fills often unheard, and some runs share the
      // ledger with another account resting the same venue ids. After every step, on each side, the book the gate
      // reads must cover what the venue may still put on the trade, in size and in committed loss, and no
      // reservation leaves (other than by a Clear) while its order may still fill or before the store holds its fills.
      // Previously 40_000 runs took 105–110 s per seed in SDK checks (48968043239), and 20_000 took
      // 107–130 s per seed (160933252401), hence the split. RISK_LEDGER_RUNS=40000 retains the full sweep.
      const RUNS = Number(process.env.RISK_LEDGER_RUNS ?? 20_000);
      const PARTS = 2;
      const STOP_LONG = stopOrder(LONG, 59_000, 0, { id: 'stop-long' });
      const STOP_SHORT = stopOrder(SHORT, 61_000, 0, { id: 'stop-short' });
      const RECORD = { long: 59_000, short: 61_000 };
      const VENUE_STOPS = [
        { id: 'stop-long', status: OrderStatus.Open, side: OrderSide.Sell, reduceOnly: true },
        { id: 'stop-short', status: OrderStatus.Open, side: OrderSide.Buy, reduceOnly: true },
      ];
      const stats = {
        steps: 0,
        lossChecks: 0,
        absorbed: 0,
        absorbedBesideHeld: 0,
        read: 0,
        notSent: 0,
        cleared: 0,
        maxSends: 0,
        hedgeRuns: 0,
        tinyRuns: 0,
        sellSends: 0,
        closes: 0,
        idleCloses: 0,
        amends: 0,
        amendsBeforeAck: 0,
        amendsOverlapping: 0,
        amendsCreated: 0,
        amendsReverted: 0,
        amendsLowering: 0,
        preexisting: 0,
        preexistingAhead: 0,
        conditional: 0,
        pastStop: 0,
        stalledRuns: 0,
        unsizedCloses: 0,
        unsizedUnheard: 0,
        decoyRuns: 0,
        releases: 0,
        entryStopAmends: 0,
        confirmedEntryStops: 0,
        unconfirmedEntryStops: 0,
        refusedEntryStops: 0,
      };
      for (let run = part - 1; run < RUNS; run += PARTS) {
        // Use bin midpoints across the original 40k seeds to retain broad census coverage.
        const sample = RUNS < 40_000 ? Math.floor(((run + 0.5) * 40_000) / RUNS) : run;
        const random = seededRandom(sample + seed);
        const pick = (n: number) => Math.floor(random() * n);
        const hedge = random() < 0.3;
        const LOT = random() < 0.15 ? 1e-10 : 0.001;
        const EPS = LOT * 1e-6;
        const mix = random();
        const count = 2 + pick(4);
        const idleUntil = pick(12);
        const stalls = random() < 0.25;
        const closers = !hedge && random() < 0.4;
        const decoy = random() < 0.3;
        stats.maxSends = Math.max(stats.maxSends, count);
        if (hedge) stats.hedgeRuns++;
        if (LOT < 0.001) stats.tinyRuns++;
        if (stalls) stats.stalledRuns++;
        if (decoy) stats.decoyRuns++;
        type Amend = {
          id: string;
          price: number;
          trigger?: number;
          total: number;
          venue: 'pending' | 'applied' | 'refused' | 'lost';
          answered: boolean;
          bracketStop?: number;
        };
        type Row = { remaining: number; status: OrderStatus; price: number; trigger?: number; amount: number };
        type Send = {
          id: string;
          vid: string;
          side: OrderSide;
          leg: ReservationLeg;
          size: number;
          price: number;
          /** A conditional entry's activation trigger; it executes at `price`. */
          trigger?: number;
          hostSize: number;
          hostPrice: number;
          hostTrigger?: number;
          market: boolean;
          clientId: boolean;
          /** Resting before the ledger started: placed with the mode off, before a reload, or elsewhere. */
          preexisting: boolean;
          /** Its earlier fills are executions the store has not landed yet, rather than in the start position. */
          ahead: boolean;
          admitted: boolean;
          venue: 'pending' | 'placed' | 'refused' | 'lost';
          acked: boolean;
          ackedVid: boolean;
          filled: number;
          cancelled: boolean;
          row: Row | null;
          amends: Amend[];
          bracket: number | null;
        };
        const sends: Send[] = Array.from({ length: count }, (_, i) => {
          const side =
            mix < 0.2 ? OrderSide.Buy : mix < 0.4 ? OrderSide.Sell : random() < 0.5 ? OrderSide.Buy : OrderSide.Sell;
          const buy = side === OrderSide.Buy;
          if (!buy) stats.sellSends++;
          const preexisting = random() < 0.15;
          const market = !preexisting && random() < 0.4;
          const size = (1 + pick(4)) * LOT;
          const price = market ? 60_000 : buy ? 59_900 + pick(99) : 60_001 + pick(99);
          const trigger = !market && random() < 0.25 ? (buy ? 59_900 + pick(99) : 60_001 + pick(99)) : undefined;
          if (preexisting) stats.preexisting++;
          if (trigger !== undefined) stats.conditional++;
          // it may have filled before: in the starting position, or still ahead of the store
          const filled = preexisting ? pick(Math.round(size / LOT)) * LOT : 0;
          const ahead = filled > 0 && random() < 0.5;
          if (ahead) stats.preexistingAhead++;
          return {
            id: `c${i}`,
            vid: `v${i}`,
            side,
            leg: hedge ? (buy ? 'long' : 'short') : 'net',
            size,
            price,
            trigger,
            hostSize: size,
            hostPrice: price,
            hostTrigger: trigger,
            market,
            clientId: random() < 0.8,
            preexisting,
            ahead,
            admitted: preexisting,
            venue: preexisting ? 'placed' : 'pending',
            acked: preexisting,
            ackedVid: preexisting,
            filled,
            bracket: null,
            cancelled: false,
            row: preexisting
              ? { remaining: size - filled, status: OrderStatus.Open, price, trigger, amount: size }
              : null,
            amends: [],
          };
        });
        const legs: ReservationLeg[] = hedge ? ['long', 'short'] : ['net'];
        const start: Partial<Record<ReservationLeg, number>> = hedge
          ? { long: pick(4) * LOT, short: pick(4) * LOT }
          : { net: (pick(7) - 3) * LOT };
        type Execution = {
          send: number;
          /** An unsized close's execution: the index of its close. */
          close?: number;
          leg: ReservationLeg;
          signed: number;
          price: number;
          lost: boolean;
          heard: boolean;
        };
        const executions: Execution[] = sends.flatMap((s, i) =>
          s.ahead
            ? [
                {
                  send: i,
                  leg: s.leg,
                  signed: s.leg === 'net' && s.side === OrderSide.Sell ? -s.filled : s.filled,
                  price: s.price,
                  lost: random() < 0.3,
                  heard: false,
                },
              ]
            : [],
        );
        type Close = {
          id: string;
          vid: string;
          side: OrderSide;
          venue: 'pending' | 'placed' | 'refused' | 'lost';
          acked: boolean;
        };
        const closes: Close[] = [];
        let landed = 0;
        let clock = 0;
        let state = NO_RESERVATIONS;
        type Snapshot = {
          issuedAt: number;
          orders: ReservationVenueRead['orders'];
          executed: number;
          positions: boolean;
        };
        const reads: Snapshot[] = [];
        type Leg = { size: number; entry: number };
        // each leg after the first `n` executions; a reduce leaves the average entry where it was
        const positionAfter = (n: number) => {
          const at = Object.fromEntries(legs.map((leg) => [leg, { size: start[leg] ?? 0, entry: 60_000 }])) as Record<
            ReservationLeg,
            Leg
          >;
          for (const e of executions.slice(0, n)) {
            const p = at[e.leg];
            const next = p.size + e.signed;
            if (Math.abs(p.size) <= EPS || Math.sign(e.signed) === Math.sign(p.size)) {
              const was = Math.abs(p.size);
              p.entry = (was * p.entry + Math.abs(e.signed) * e.price) / (was + Math.abs(e.signed));
            } else if (Math.sign(next) === -Math.sign(p.size) && Math.abs(next) > EPS) p.entry = e.price;
            p.size = next;
          }
          return at;
        };
        const positionsOf = (at: Record<ReservationLeg, Leg>) => {
          if (hedge) {
            const hedged = { positionMode: PositionMode.Hedged };
            return [
              ...(at.long.size > EPS ? [openPosition(LONG, at.long.size, at.long.entry, LINEAR_BTCUSDT, hedged)] : []),
              ...(at.short.size > EPS
                ? [openPosition(SHORT, at.short.size, at.short.entry, LINEAR_BTCUSDT, hedged)]
                : []),
            ];
          }
          if (at.net.size > EPS) return [openPosition(LONG, at.net.size, at.net.entry)];
          return at.net.size < -EPS ? [openPosition(SHORT, -at.net.size, at.net.entry)] : [];
        };
        // one-way: this side's resting entries earn no closing credit, so only a position on it counts
        const onSide = (at: Record<ReservationLeg, Leg>, side: OrderSide) =>
          hedge
            ? at[side === OrderSide.Buy ? 'long' : 'short'].size
            : Math.max(0, side === OrderSide.Buy ? at.net.size : -at.net.size);
        const opening = (s: Send, size: number) => (s.leg === 'net' && s.side === OrderSide.Sell ? -size : size);
        const isOpen = (s: Send) => s.venue === 'placed' && !s.cancelled && s.filled < s.size - EPS;
        const venueRemaining = (s: Send) =>
          !s.admitted ? 0 : s.venue === 'pending' ? s.size : isOpen(s) ? s.size - s.filled : 0;
        const reservationOf = (s: Send) => (s.preexisting ? restingId(s.vid) : s.id);
        const holds = (id: string) => state.sends.some((r) => r.sendId === id);
        const ours = (st: EnforcedRiskReservations) => ({
          sends: st.sends.filter((r) => r.account === ACCOUNT),
          journals: st.journals.filter((j) => j.account === ACCOUNT),
        });
        // what the trader cleared leaves by a Clear; every other release must be backed by the venue
        const clearedIds = new Set<string>();
        const heldNow = () => new Set(ours(state).sends.map((r) => r.sendId));
        let heldBefore = new Set<string>();
        // the first gate after load reserves what was already resting; later gates may run it again
        const reserveResting = () => {
          const book = enforcedRiskBook({ positions: positionsOf(positionAfter(landed)), orders: rows() });
          state = reserveRestingEntries(state, book, ACCOUNT, SYMBOL, { at: clock, hedged: hedge });
        };
        const rows = () =>
          sends.flatMap((s) =>
            s.row
              ? [
                  limitEntry(s.side === OrderSide.Buy ? LONG : SHORT, s.row.trigger ?? s.row.price, s.row.amount, {
                    id: s.row.status === OrderStatus.Creating ? `ghost-${s.id}` : s.vid,
                    clientOrderId: s.clientId ? s.id : undefined,
                    remaining: s.row.remaining,
                    filled: s.row.amount - s.row.remaining,
                    status: s.row.status,
                    type: s.market
                      ? OrderType.Market
                      : s.row.trigger !== undefined
                        ? OrderType.Conditional
                        : OrderType.Limit,
                    ...(s.row.trigger !== undefined ? { extra: { conditionalOrderPrice: s.row.price } } : {}),
                  }),
                ]
              : [],
          );
        const rowOf = (s: Send, status = OrderStatus.Open): Row => ({
          remaining: s.size - s.filled,
          status,
          price: s.price,
          trigger: s.trigger,
          amount: s.size,
        });
        const check = (after: string) => {
          stats.steps++;
          const store = positionAfter(landed);
          const venue = positionAfter(executions.length);
          const book = withReservations(
            enforcedRiskBook({
              positions: positionsOf(store),
              orders: [STOP_LONG, STOP_SHORT, ...rows()],
              farthestBrackets: RECORD,
            }),
            state,
            ACCOUNT,
            SYMBOL,
          );
          const fail = (what: string) =>
            new Error(
              `run ${run} (sample ${sample}), after ${after}: ${what}: ${JSON.stringify({ hedge, LOT, start, sends, executions, landed, state })}`,
            );
          for (const side of [OrderSide.Buy, OrderSide.Sell]) {
            // an unsized close in flight opens nothing: the walk never prices it, so neither does this
            const working =
              book.orders
                .filter((o) => isWorkingOpeningOrder(o, side))
                .reduce((t, o) => t + book.nativeRemaining(o), 0) +
              (book.extraEntries ?? [])
                .filter((e) => e.side === side && !e.closeOnly)
                .reduce((t, e) => t + e.nativeSize, 0);
            const truth = sends.filter((s) => s.side === side).reduce((t, s) => t + venueRemaining(s), 0);
            const countedReach = onSide(store, side) + working;
            const venueReach = onSide(venue, side) + truth;
            if (countedReach < venueReach - EPS)
              throw fail(`${side} counts ${countedReach}, the venue may reach ${venueReach}`);
          }
          // the walk itself treats sizes under 1e-9 as flat, so 1e-10 lots are checked in size only
          if (random() < 0.25 && LOT >= 0.001) {
            stats.lossChecks++;
            const trueBook = enforcedRiskBook({
              positions: positionsOf(venue),
              orders: [STOP_LONG, STOP_SHORT],
              farthestBrackets: RECORD,
              extraEntries: sends
                .filter((s) => venueRemaining(s) > EPS)
                .map((s) => ({
                  side: s.side,
                  price: s.price,
                  nativeSize: venueRemaining(s),
                  marketFilled: s.market,
                  ...(s.trigger !== undefined ? { trigger: s.trigger } : {}),
                  stop: s.bracket,
                })),
            });
            for (const side of [LONG, SHORT]) {
              const countedLoss = readEnforcedRiskBudget(book, side)?.committedLoss;
              const trueLoss = readEnforcedRiskBudget(trueBook, side)?.committedLoss;
              // float noise only: one lot here is about $1 of loss
              if (countedLoss === undefined || trueLoss === undefined || countedLoss < trueLoss * (1 - 1e-6)) {
                throw fail(`${side} committed loss ${countedLoss}, true ${trueLoss}`);
              }
            }
          }
          // a release the trader did not make: its order can no longer fill, and the store holds all it filled
          const now = heldNow();
          for (const id of heldBefore) {
            if (now.has(id) || clearedIds.has(id)) continue;
            stats.releases++;
            const s = sends.find((o) => o.id === id || restingId(o.vid) === id);
            const c = closes.find((o) => o.id === id);
            const mine = (e: Execution) =>
              s ? e.close === undefined && sends[e.send] === s : e.close === closes.indexOf(c as Close);
            const unlanded = executions.slice(landed).some(mine);
            const mayFill = s ? venueRemaining(s) > EPS : c?.venue === 'pending';
            // a send's row re-reserved under its resting id still holds it
            const rereserved = s && !s.preexisting && now.has(restingId(s.vid));
            if ((mayFill || unlanded) && !rereserved)
              throw fail(`${id} released while it ${mayFill ? 'may still fill' : 'has fills the store lacks'}`);
          }
          heldBefore = now;
        };
        const tally = (before: EnforcedRiskReservations, key: 'absorbed' | 'read' | 'notSent' | 'cleared') => {
          stats[key] += Math.max(0, before.sends.length - state.sends.length);
        };
        const land = (to: number) => {
          landed = Math.max(landed, to);
          const before = state;
          const at = positionAfter(landed);
          state = absorbFills(state, ACCOUNT, SYMBOL, Object.fromEntries(legs.map((leg) => [leg, at[leg].size])));
          // a fill released its send while another send stayed held
          if (ours(state).sends.length > 0 && state.sends.length < before.sends.length) stats.absorbedBesideHeld++;
          tally(before, 'absorbed');
        };
        const hear = (e: Execution) => {
          e.heard = true;
          const c = e.close === undefined ? undefined : closes[e.close];
          const s = c ? undefined : sends[e.send];
          const side =
            e.leg === 'short'
              ? e.signed > 0
                ? OrderSide.Sell
                : OrderSide.Buy
              : e.signed > 0
                ? OrderSide.Buy
                : OrderSide.Sell;
          state = recordFill(
            state,
            {
              account: ACCOUNT,
              symbol: SYMBOL,
              leg: e.leg,
              side,
              nativeSize: Math.abs(e.signed),
              price: e.price,
              orderId: c ? c.vid : s ? s.vid : 'close',
              clientOrderId: c ? c.id : s?.clientId ? s.id : undefined,
              heardAt: clock,
            },
            positionAfter(landed)[e.leg].size,
          );
        };
        const execute = (i: number, size: number, price: number) => {
          const s = sends[i];
          s.filled += size;
          const lost = random() < (stalls ? 0.2 : 0.05);
          executions.push({ send: i, leg: s.leg, signed: opening(s, size), price, lost, heard: false });
        };
        // written in the same step as the check that admitted it
        const admit = (s: Send) => {
          s.admitted = true;
          state = reserveSend(state, {
            sendId: s.id,
            clientIds: s.clientId ? [s.id] : [],
            account: ACCOUNT,
            symbol: SYMBOL,
            side: s.side,
            leg: s.leg,
            price: s.price,
            nativeSize: s.size,
            marketFilled: s.market,
            ...(s.trigger !== undefined ? { trigger: s.trigger } : {}),
            // admitted beside the stops, it rides them; a resting reservation's stop is unknown (round 15)
            bracketStop: null,
          });
          if (s.clientId && random() < 0.5) s.row = rowOf(s, OrderStatus.Creating);
        };
        const actions: (() => boolean)[] = [
          // admit, after an opening stretch with nothing held
          () => {
            const s = sends.find((o) => !o.admitted);
            if (!s || clock <= idleUntil) return false;
            admit(s);
            return true;
          },
          // the venue decides
          () => {
            const ready = sends.filter((o) => o.admitted && o.venue === 'pending');
            if (ready.length === 0) return false;
            const r = random();
            const i = sends.indexOf(ready[pick(ready.length)]);
            const s = sends[i];
            s.venue = r < 0.75 ? 'placed' : r < 0.85 ? 'refused' : 'lost';
            // a market send fills at once, in one or two executions, at or better than its assumed fill
            if (s.venue === 'placed' && s.market) {
              const first = s.size > LOT && random() < 0.5 ? LOT : s.size;
              for (const size of first < s.size ? [first, s.size - first] : [first]) {
                execute(i, size, s.side === OrderSide.Buy ? 60_000 - pick(5) : 60_000 + pick(5));
              }
            }
            return true;
          },
          // the answer, or a timeout; nothing still in flight can land after readAfter
          () => {
            const ready = sends.filter((o) => o.admitted && !o.acked && o.venue !== 'pending' && holds(o.id));
            if (ready.length === 0) return false;
            const s = ready[pick(ready.length)];
            s.acked = true;
            const before = state;
            if (s.venue === 'refused' && random() < 0.6) {
              state = releaseNotSent(state, s.id);
              tally(before, 'notSent');
            } else {
              const venueOrderIds = s.venue === 'placed' && random() < 0.85 ? [s.vid] : [];
              s.ackedVid = venueOrderIds.length > 0;
              state = acknowledgeSend(state, s.id, { venueOrderIds, readAfter: clock + 1 + pick(3) });
            }
            return true;
          },
          // a fill, its event maybe lost
          () => {
            const open = sends.map((o, i) => [o, i] as const).filter(([o]) => isOpen(o));
            if (open.length === 0) return false;
            const [s, i] = open[pick(open.length)];
            const lots = Math.round((s.size - s.filled) / LOT);
            execute(i, (1 + pick(lots)) * LOT, s.price);
            return true;
          },
          () => {
            const open = sends.filter(isOpen);
            if (open.length === 0) return false;
            open[pick(open.length)].cancelled = true;
            return true;
          },
          // a reduce-only close, stop or take profit: heard before any frame that holds it
          () => {
            const venue = positionAfter(executions.length);
            const open = legs.filter((leg) => Math.abs(venue[leg].size) >= LOT - EPS);
            if (open.length === 0 || random() < 0.5) return false;
            const leg = open[pick(open.length)];
            const size = venue[leg].size;
            const close = (1 + pick(Math.round(Math.abs(size) / LOT))) * LOT;
            const e: Execution = {
              send: -1,
              leg,
              signed: -Math.sign(size) * close,
              price: 60_000,
              lost: false,
              heard: false,
            };
            executions.push(e);
            hear(e);
            stats.closes++;
            if (ours(state).sends.length === 0) stats.idleCloses++;
            return true;
          },
          // the store position lands a later prefix of the executions
          () => {
            if (landed >= executions.length) return false;
            land(landed + 1 + pick(executions.length - landed));
            return true;
          },
          // a fill event arrives, in any order
          () => {
            const waiting = executions.filter((e) => !e.heard && !e.lost);
            if (waiting.length === 0) return false;
            hear(waiting[pick(waiting.length)]);
            return true;
          },
          // a row appears, goes stale, or vanishes (a retired ghost, a TTL)
          () => {
            const s = sends[pick(count)];
            if (!s.admitted) return false;
            if (random() < (stalls ? 0.5 : 0.3)) s.row = null;
            else if (isOpen(s)) s.row = rowOf(s);
            else if (s.venue !== 'pending') s.row = null;
            return true;
          },
          // a venue read is issued now, and lands later
          () => {
            reads.push({
              issuedAt: clock,
              orders: [
                ...VENUE_STOPS,
                ...sends.filter(isOpen).map((o) => ({
                  id: o.vid,
                  ...(o.clientId ? { clientOrderId: o.id } : {}),
                  status: OrderStatus.Open,
                  side: o.side,
                })),
              ],
              executed: executions.length,
              positions: random() < 0.9,
            });
            return true;
          },
          () => {
            if (reads.length === 0) return false;
            const [snapshot] = reads.splice(pick(reads.length), 1);
            if (snapshot.positions) landed = Math.max(landed, snapshot.executed);
            const at = positionAfter(snapshot.executed);
            const before = state;
            state = applyVenueRead(state, ACCOUNT, SYMBOL, {
              issuedAt: snapshot.issuedAt,
              orders: snapshot.orders,
              positions: snapshot.positions ? Object.fromEntries(legs.map((leg) => [leg, at[leg].size])) : {},
            });
            tally(before, 'read');
            return true;
          },
          // the trader clears a send the venue has finished, its fills heard, landed or neither
          () => {
            const done = [
              ...sends.filter((o) => holds(reservationOf(o)) && o.venue !== 'pending' && !isOpen(o)).map(reservationOf),
              ...closes.filter((o) => holds(o.id) && o.venue !== 'pending').map((o) => o.id),
            ];
            if (done.length === 0 || random() < 0.8) return false;
            const before = state;
            const id = done[pick(done.length)];
            clearedIds.add(id);
            state = clearReservation(state, id, clock);
            tally(before, 'cleared');
            return true;
          },
          // a risk-adding amend of a resting order the page can address: by its row or the ack's venue id
          () => {
            const able = sends.filter(
              (o) => o.venue === 'placed' && !o.market && (o.ackedVid || o.row?.status === OrderStatus.Open),
            );
            if (able.length === 0) return false;
            const s = able[pick(able.length)];
            const view = s.row?.status === OrderStatus.Open ? s.row : null;
            const shownFilled = view ? view.amount - view.remaining : 0;
            const buy = s.side === OrderSide.Buy;
            const activation = buy
              ? Math.min(s.hostPrice, s.hostTrigger ?? s.hostPrice)
              : Math.max(s.hostPrice, s.hostTrigger ?? s.hostPrice);
            const oldBracket = ours(state).sends.find((held) => held.venueOrderIds.includes(s.vid))?.bracketStop;
            const changesStop =
              oldBracket == null && random() < 0.35 && (buy ? activation > 59_002 : activation < 60_998);
            const bracketStop = changesStop
              ? buy
                ? 59_001 + pick(Math.floor(activation - 59_001))
                : 60_999 - pick(Math.floor(60_999 - activation))
              : undefined;
            // toward the market adds risk; away from it, toward the stop, lowers it. A trigger can pass the stop;
            // the limit, where it executes, stays near the market, since this venue's price never moves
            const lowering = random() < 0.4;
            const direction = lowering ? -1 : 1;
            const toward = (from: number, step: number) =>
              buy ? Math.min(59_999, from + step) : Math.max(60_001, from - step);
            const price = changesStop ? s.hostPrice : toward(s.hostPrice, direction * (1 + pick(40)));
            const trigger = changesStop
              ? s.hostTrigger
              : s.hostTrigger === undefined
                ? undefined
                : toward(s.hostTrigger, direction * (1 + pick(1_500)));
            const total = changesStop ? s.hostSize : Math.max(shownFilled + LOT, s.hostSize + (pick(4) - 1) * LOT);
            const amendId = `${s.id}-a${s.amends.length}`;
            // the amend's gate reserves resting rows no reservation holds, as every gate may
            const before = state.sends.length;
            reserveResting();
            const amend: ReservationAmend = {
              amendId,
              venueOrderId: s.vid,
              ...(s.clientId ? { clientOrderId: s.id } : {}),
              account: ACCOUNT,
              symbol: SYMBOL,
              side: s.side,
              leg: s.leg,
              price,
              ...(trigger !== undefined ? { trigger } : {}),
              marketFilled: false,
              nativeFilled: shownFilled,
              nativeRemaining: total - shownFilled,
              ...(bracketStop === undefined ? {} : { bracketStop }),
            };
            try {
              state = reserveAmend(state, amend);
            } catch (error) {
              // its order is reserved nowhere and shows no row to reserve: the host does not send it
              if (error instanceof EnforcedRiskReservationError && error.code === 'notReserved') return true;
              throw error;
            }
            if (s.amends.some((a) => !a.answered)) stats.amendsOverlapping++;
            if (!s.acked) stats.amendsBeforeAck++;
            s.amends.push({
              id: amendId,
              price,
              trigger,
              total,
              venue: 'pending',
              answered: false,
              ...(bracketStop === undefined ? {} : { bracketStop }),
            });
            if (bracketStop !== undefined) stats.entryStopAmends++;
            if (trigger !== undefined && (buy ? trigger < 59_000 : trigger > 61_000)) stats.pastStop++;
            s.hostPrice = price;
            s.hostTrigger = trigger;
            s.hostSize = total;
            stats.amends++;
            if (lowering) stats.amendsLowering++;
            if (state.sends.length > before) stats.amendsCreated++;
            return true;
          },
          // the venue applies an order's amends in the order sent
          () => {
            const waiting = sends.filter((o) => o.amends.some((a) => a.venue === 'pending'));
            if (waiting.length === 0) return false;
            const s = waiting[pick(waiting.length)];
            const amend = s.amends.find((a) => a.venue === 'pending');
            if (!amend) return false;
            const r = random();
            if (r < (stalls ? 0.4 : 0.1)) amend.venue = 'lost';
            else if (r < 0.85 && isOpen(s) && amend.total > s.filled + EPS) {
              amend.venue = 'applied';
              s.size = amend.total;
              s.price = amend.price;
              s.trigger = amend.trigger;
              if (amend.bracketStop !== undefined) s.bracket = amend.bracketStop;
            } else amend.venue = 'refused';
            return true;
          },
          // an amend's answer, or its timeout
          () => {
            const ready = sends.flatMap((o) =>
              o.amends.filter((a) => a.venue !== 'pending' && !a.answered).map((a) => [o, a] as const),
            );
            if (ready.length === 0) return false;
            const [s, amend] = ready[pick(ready.length)];
            amend.answered = true;
            if (amend.venue === 'refused' && random() < 0.6) {
              const before = state;
              state = releaseNotSent(state, amend.id);
              if (state !== before) stats.amendsReverted++;
              if (amend.bracketStop !== undefined) stats.refusedEntryStops++;
            } else {
              // an applied amend is usually answered as accepted; otherwise it timed out
              const applied = amend.venue === 'applied';
              const accepted = applied && random() < 0.8;
              const confirmation =
                amend.bracketStop !== undefined && s.bracket === amend.bracketStop && random() < 0.8
                  ? {
                      stop: amend.bracketStop,
                      scope: random() < 0.8 ? ('order' as const) : ('position' as const),
                      replacesPrevious: random() < 0.9,
                    }
                  : undefined;
              const beforeBracket = ours(state).sends.find((held) => held.venueOrderIds.includes(s.vid))?.bracketStop;
              state = acknowledgeSend(state, amend.id, {
                venueOrderIds: applied && random() < 0.5 ? [s.vid] : [],
                readAfter: clock + 1 + pick(3),
                accepted,
                ...(confirmation ? { confirmedBracket: confirmation } : {}),
              });
              if (amend.bracketStop !== undefined) {
                const now = ours(state).sends.find((held) => held.venueOrderIds.includes(s.vid));
                if (beforeBracket == null && typeof now?.bracketStop === 'number') stats.confirmedEntryStops++;
                else stats.unconfirmedEntryStops++;
              }
            }
            return true;
          },
          // a later gate reserves resting rows again: idempotent, and stale rows only overcount
          () => {
            reserveResting();
            return true;
          },
          // one-way: an unsized reduce-only close goes out against the position the store shows
          () => {
            const net = positionAfter(landed).net?.size ?? 0;
            if (!closers || Math.abs(net) < LOT - EPS) return false;
            const c: Close = {
              id: `z${closes.length}`,
              vid: `vz${closes.length}`,
              side: net > 0 ? OrderSide.Sell : OrderSide.Buy,
              venue: 'pending',
              acked: false,
            };
            closes.push(c);
            state = reserveSend(state, {
              sendId: c.id,
              clientIds: [c.id],
              account: ACCOUNT,
              symbol: SYMBOL,
              side: c.side,
              leg: 'net',
              price: 60_000,
              nativeSize: 0,
              marketFilled: true,
              closeOnly: true,
            });
            stats.unsizedCloses++;
            return true;
          },
          // the venue takes it or not: it closes whatever is left of the position on its side, reduce-only
          () => {
            const pending = closes.filter((o) => o.venue === 'pending');
            if (pending.length === 0) return false;
            const c = pending[pick(pending.length)];
            const r = random();
            c.venue = r < 0.8 ? 'placed' : r < 0.9 ? 'refused' : 'lost';
            if (c.venue !== 'placed') return true;
            const net = positionAfter(executions.length).net.size;
            const closing = c.side === OrderSide.Sell ? Math.max(0, net) : Math.max(0, -net);
            if (closing <= EPS) return true;
            const lost = random() < 0.4;
            if (lost) stats.unsizedUnheard++;
            executions.push({
              send: -1,
              close: closes.indexOf(c),
              leg: 'net',
              signed: c.side === OrderSide.Sell ? -closing : closing,
              price: 60_000,
              lost,
              heard: false,
            });
            return true;
          },
          () => {
            const ready = closes.filter((o) => !o.acked && o.venue !== 'pending' && holds(o.id));
            if (ready.length === 0) return false;
            const c = ready[pick(ready.length)];
            c.acked = true;
            if (c.venue === 'refused' && random() < 0.6) state = releaseNotSent(state, c.id);
            else {
              const venueOrderIds = c.venue === 'placed' && random() < 0.85 ? [c.vid] : [];
              state = acknowledgeSend(state, c.id, { venueOrderIds, readAfter: clock + 1 + pick(3) });
            }
            return true;
          },
          // An unread entry's stop is replaced without changing its price or size; the answer may still be lost.
          () => {
            const able = sends.filter(
              (s) =>
                isOpen(s) &&
                !s.market &&
                s.row?.status === OrderStatus.Open &&
                s.row.price === s.price &&
                s.row.amount === s.size &&
                s.amends.every((amend) => amend.answered),
            );
            const s = able[pick(able.length)];
            if (!s || !s.row) return false;
            reserveResting();
            const held = ours(state).sends.find((r) => r.venueOrderIds.includes(s.vid));
            if (!held || held.pendingAmends || held.bracketStop != null) return false;
            const buy = s.side === OrderSide.Buy;
            const activation = buy ? Math.min(s.price, s.trigger ?? s.price) : Math.max(s.price, s.trigger ?? s.price);
            if (buy ? activation <= 59_002 : activation >= 60_998) return false;
            const bracketStop = buy
              ? 59_001 + pick(Math.floor(activation - 59_001))
              : 60_999 - pick(Math.floor(60_999 - activation));
            const amendId = `${s.id}-a${s.amends.length}`;
            const pending = reserveAmend(state, {
              amendId,
              venueOrderId: s.vid,
              account: ACCOUNT,
              symbol: SYMBOL,
              side: s.side,
              leg: s.leg,
              price: s.price,
              marketFilled: false,
              ...(s.trigger === undefined ? {} : { trigger: s.trigger }),
              nativeFilled: s.row.amount - s.row.remaining,
              nativeRemaining: s.row.remaining,
              bracketStop,
            });
            const roll = random();
            const accepted = roll < 0.55;
            const applied = accepted || (roll < 0.8 && random() < 0.5);
            if (applied) s.bracket = bracketStop;
            s.amends.push({
              id: amendId,
              price: s.price,
              trigger: s.trigger,
              total: s.size,
              bracketStop,
              venue: applied ? 'applied' : roll < 0.8 ? 'lost' : 'refused',
              answered: true,
            });
            stats.amends++;
            stats.entryStopAmends++;
            if (roll >= 0.8) {
              state = releaseNotSent(pending, amendId);
              stats.refusedEntryStops++;
            } else {
              state = acknowledgeSend(pending, amendId, {
                readAfter: clock + 1,
                ...(accepted
                  ? {
                      accepted: true,
                      confirmedBracket: { stop: bracketStop, scope: 'order' as const, replacesPrevious: true },
                    }
                  : {}),
              });
              if (accepted) stats.confirmedEntryStops++;
              else stats.unconfirmedEntryStops++;
            }
            return true;
          },
        ];
        // fills, their events and position frames come often; venue reads are rarer
        const weights = [2, 2, 2, 3, 1, 1.2, 3, 3, 1, 0.4, 0.4, 1, 0.8, 1, 1, 0.2, 0.5, 1, 1, 1];
        const total = weights.reduce((t, w) => t + w, 0);
        // another account shares the ledger and rests orders under the same venue ids
        if (decoy) {
          state = reserveRestingEntries(state, enforcedRiskBook({ orders: rows() }), 'decoy', SYMBOL, {
            at: clock,
            hedged: hedge,
          });
        }
        reserveResting();
        heldBefore = heldNow();
        check('ledger start');
        for (let step = 0; step < 70; step++) {
          clock++;
          let roll = random() * total;
          const action = weights.findIndex((w) => (roll -= w) < 0);
          if (actions[action]()) check(`action ${action} at step ${step}`);
        }
        // drain: every send and amend is decided and finished at the venue, every surviving event is heard
        // and landed, and a read issued after every readAfter lands
        for (const s of sends) {
          if (!s.admitted) admit(s);
          if (s.venue === 'pending') s.venue = 'lost';
          s.cancelled = true;
          for (const amend of s.amends) if (amend.venue === 'pending') amend.venue = 'lost';
        }
        for (const s of sends) {
          if (!s.acked && holds(s.id)) {
            s.acked = true;
            state = acknowledgeSend(state, s.id, { readAfter: clock });
          }
          for (const amend of s.amends) {
            if (amend.answered) continue;
            amend.answered = true;
            state = acknowledgeSend(state, amend.id, { readAfter: clock });
          }
        }
        for (const c of closes) {
          if (c.venue === 'pending') c.venue = 'lost';
          if (!c.acked && holds(c.id)) {
            c.acked = true;
            state = acknowledgeSend(state, c.id, { readAfter: clock });
          }
        }
        clock += 10;
        for (const e of executions) if (!e.heard && !e.lost) hear(e);
        land(executions.length);
        check('drain');
        // a close with no venue id waits for the trader: a live reduce-only stop is a read's only sight of it
        for (const r of ours(state).sends) {
          if (r.closeOnly && r.venueOrderIds.length === 0) {
            clearedIds.add(r.sendId);
            state = clearReservation(state, r.sendId, clock);
          }
        }
        check('closes cleared');
        clock++;
        const before = state;
        const at = positionAfter(executions.length);
        state = applyVenueRead(state, ACCOUNT, SYMBOL, {
          issuedAt: clock,
          orders: VENUE_STOPS,
          positions: Object.fromEntries(legs.map((leg) => [leg, at[leg].size])),
        });
        tally(before, 'read');
        check('final read');
        expect(ours(state), `run ${run} (sample ${sample}): ${JSON.stringify({ state, executions, clock })}`).toEqual(NO_RESERVATIONS);
      }
      // The census covers the whole seed, so it is checked on both parts' totals once the second has run.
      const census = ledgerCensus.get(seed) ?? { parts: new Set<number>(), stats: { ...stats } };
      if (census.parts.size > 0)
        for (const key of Object.keys(stats) as (keyof typeof stats)[])
          census.stats[key] = key === 'maxSends' ? Math.max(census.stats[key], stats[key]) : census.stats[key] + stats[key];
      census.parts.add(part);
      ledgerCensus.set(seed, census);
      if (census.parts.size < PARTS) return;
      const total = census.stats;
      expect(total.maxSends).toBe(5);
      // both modes, both sides, tiny lots, closes while nothing is held, amends of every kind, older orders
      expect(total.hedgeRuns).toBeGreaterThan(RUNS / 5);
      expect(total.tinyRuns).toBeGreaterThan(RUNS / 10);
      expect(total.sellSends).toBeGreaterThan(RUNS);
      expect(total.idleCloses).toBeGreaterThan(RUNS / 10);
      expect(total.amendsOverlapping).toBeGreaterThan(RUNS / 4);
      expect(total.amendsBeforeAck).toBeGreaterThan(100);
      expect(total.amendsCreated).toBeGreaterThan(RUNS / 20);
      expect(total.amendsReverted).toBeGreaterThan(RUNS / 20);
      expect(total.amendsLowering).toBeGreaterThan(RUNS / 4);
      expect(total.preexisting).toBeGreaterThan(RUNS / 4);
      expect(total.preexistingAhead).toBeGreaterThan(RUNS / 20);
      // trigger entries dragged past the stop, stalls, unsized closes heard or not, and a shared ledger
      expect(total.conditional).toBeGreaterThan(RUNS / 2);
      expect(total.pastStop).toBeGreaterThan(RUNS / 50);
      expect(total.stalledRuns).toBeGreaterThan(RUNS / 5);
      expect(total.unsizedCloses).toBeGreaterThan(RUNS / 4);
      expect(total.unsizedUnheard).toBeGreaterThan(RUNS / 40);
      expect(total.decoyRuns).toBeGreaterThan(RUNS / 5);
      expect(total.releases).toBeGreaterThan(RUNS * 2);
      expect(total.steps).toBeGreaterThan(RUNS * 15);
      expect(total.lossChecks).toBeGreaterThan(RUNS * 3);
      // every release path is exercised, and fills release sends while others are still held
      expect(total.absorbed).toBeGreaterThan(RUNS / 8);
      expect(total.absorbedBesideHeld).toBeGreaterThan(RUNS / 20);
      expect(total.read).toBeGreaterThan(RUNS * 2);
      expect(total.notSent).toBeGreaterThan(RUNS / 12);
      expect(total.cleared).toBeGreaterThan(RUNS / 5);
      expect(total.entryStopAmends).toBeGreaterThan(RUNS / 10);
      expect(total.confirmedEntryStops).toBeGreaterThan(RUNS / 100);
      expect(total.unconfirmedEntryStops).toBeGreaterThan(RUNS / 100);
      expect(total.refusedEntryStops).toBeGreaterThan(RUNS / 100);
    },
  );
});

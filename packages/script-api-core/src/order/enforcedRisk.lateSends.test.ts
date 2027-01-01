import type { Order } from '@tealstreet/safe-cex/src/types';

import { describe, expect, it } from 'vitest';
import { OrderSide, OrderStatus, OrderStopScope, PositionSide } from '@tealstreet/safe-cex/src/types';
import {
  type EnforcedRiskBook,
  decideEnforcedRisk,
  decideEntryStopAmend,
  decideStopEdit,
  enforceOpeningRisk,
  listExactVenueWorlds,
  readEnforcedRiskBudget,
} from './enforcedRisk';
import {
  enforcedRiskBook,
  LINEAR_BTCUSDT,
  limitEntry,
  marketBuy,
  marketSell,
  openPosition,
  stopOrder,
  workedExamples,
} from './enforcedRisk.fixtures';
import {
  NO_RESERVATIONS,
  reserveAmend,
  reserveRestingEntries,
  withReservations,
  type EnforcedRiskReservations,
} from './enforcedRiskReservations';
import {
  LONG,
  SHORT,
  unboundedWarning,
  decide,
  seededRandom,
  type VenueStop,
  type VenueEntry,
  type VenueLot,
  walkVenue,
} from './enforcedRisk.testHelpers';

describe('TEAL-559: a Partial bracket survives beside a later Full bracket', () => {
  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
    const record = (side: PositionSide, price: number) => (side === LONG ? { long: price } : { short: price });
    const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.5, price: 0.01 } };
    // An opening for 2 with a Partial stop at 86, a Full position stop at 90, a buy at 88 with a Full stop at 75 and a buy
    // at 86 with none. If the Partial outlives the flat at 90 (Bybit cancels it, TEAL-587; the gate does not rely on that),
    // it closes the 88 buy at 86 beside its Full bracket, which goes with the position: the 86 buy fills unstopped.
    const world = (extra: Partial<Parameters<typeof walkVenue>[0]> = {}) =>
      walkVenue({
        isLong,
        fee: 0,
        buffer: 0,
        held: [{ size: 2, price: 100, id: 'opening' }],
        stops: [{ price: at(90), exit: at(90), size: 'whole', position: true }],
        brackets: [{ price: at(86), size: 2, scope: 'order' }],
        entries: [
          { id: 'full', price: at(88), size: 1, bracket: at(75), scope: 'position' },
          { id: 'bare', price: at(86), size: 1 },
        ],
        mode: 'wholeStops',
        mixed: true,
        dropOnFlat: 'brackets',
        ...extra,
      });

    it(`${side}: the oracle walks the surviving Partial world`, () => {
      const walked = world();
      expect(walked.loss).toBe(Infinity);
      expect([...walked.stranded]).toEqual(['bare']);
      // replaced by the Full bracket, the Partial is gone and the Full bracket at 75 closes the bare buy (44); with the 88
      // buy's own stop Partial too, that stop survives the flat and closes it (33)
      expect(world({ mixed: false }).loss).toBe(44);
      expect(
        world({
          entries: [
            { id: 'full', price: at(88), size: 1, bracket: at(75), scope: 'order' },
            { id: 'bare', price: at(86), size: 1 },
          ],
        }).loss,
      ).toBe(33);
      // a fill of the 88 buy in part leaves the same Partial flattening the trade
      expect(world({ partial: 0.5 }).loss).toBe(Infinity);
    });

    it(`${side}: the listing keeps a resting Partial beside the Full bracket of an entry filling after it`, () => {
      // Review of #4278: O (95, stop 80) fills before E (92, stop 75). E's Full bracket replaces the whole stop at 50 and
      // leaves O's Partial working; the sized stops at 85 and 83 and the Partial at 80 flatten the trade, the Full
      // bracket goes with the position, and the bare buy at 78 fills unstopped.
      const book = {
        ...enforcedRiskBook({
          market: { ...market, precision: { amount: 1, price: 0.01 } },
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 200 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(85), 1, { id: 's85' }),
            stopOrder(side, at(83), 1, { id: 's83' }),
            stopOrder(side, at(50), 0, { id: 'whole' }),
            limitEntry(side, at(95), 1, { id: 'O', stopLoss: at(80) }),
            limitEntry(side, at(92), 1, { id: 'E', stopLoss: at(75) }),
            limitEntry(side, at(78), 1, { id: 'F' }),
          ],
          farthestBrackets: record(side, at(75)),
        }),
        bracketStopOf: (order: Order) => (order.id === 'F' ? null : undefined),
      };
      const worlds = listExactVenueWorlds(book, side);
      expect(worlds).toBeDefined();
      const keeps = (world: NonNullable<typeof worlds>[number], entry: string) => {
        const scope = world.scopes[entry];
        return scope !== undefined && scope !== 'perOrder' && scope.keepsPartials;
      };
      const survived = worlds!.find(
        (world) =>
          world.scopes['entry:0'] === 'perOrder' &&
          keeps(world, 'entry:1') &&
          (world.scopes['entry:1'] as { replaces: readonly string[] }).replaces.length === 0 &&
          world.loss === Infinity,
      );
      expect(survived).toBeDefined();
      expect(
        walkVenue({
          isLong,
          fee: 0,
          buffer: 0,
          held: [{ size: 1, price: 100, id: 'held' }],
          stops: [
            { price: at(85), exit: at(85), size: 1 },
            { price: at(83), exit: at(83), size: 1 },
            { price: at(50), exit: at(50), size: 'whole' },
          ],
          entries: [
            { id: 'O', price: at(95), size: 1, bracket: at(80), scope: 'order' },
            { id: 'E', price: at(92), size: 1, bracket: at(75), scope: 'position' },
            { id: 'F', price: at(78), size: 1 },
          ],
          mode: 'wholeStops',
          mixed: true,
          dropOnFlat: 'brackets',
        }).stranded,
      ).toEqual(new Set(['F']));
      const add = isLong ? marketBuy(100, 1, { attachedStop: at(99) }) : marketSell(100, 1, { attachedStop: at(99) });
      expect(decide(book, add).kind).toBe('refuse');
    });

    it(`${side}: the gate refuses an add beside that Bybit book`, () => {
      const book = {
        ...enforcedRiskBook({
          market,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 200 },
          orders: [
            stopOrder(side, at(90), 0, { id: 'fullStop', extra: { stopScope: OrderStopScope.Position } }),
            limitEntry(side, at(88), 1, { id: 'full', stopLoss: at(75) }),
            limitEntry(side, at(86), 1, { id: 'bare' }),
          ],
          farthestBrackets: record(side, at(75)),
          extraEntries: [
            { side: entrySide, price: 100, nativeSize: 2, marketFilled: true, stop: at(86), filled: true },
          ],
        }),
        bracketStopOf: (order: Order) => (order.id === 'bare' ? null : undefined),
      };
      expect(readEnforcedRiskBudget(book, side)?.committedLoss).toBe(Infinity);
      const decision = decide(
        book,
        isLong ? marketBuy(100, 1, { attachedStop: at(99) }) : marketSell(100, 1, { attachedStop: at(99) }),
      );
      expect(decision).toMatchObject({ kind: 'refuse', reason: 'beyondLastStop' });
    });

    it(`${side}: one Full stop beside entries with their own stops caps at the most the venue holds`, () => {
      // What Auto SL leaves on Bybit (TEAL-1076). A surviving Partial flattens some fills of a later entry and not others;
      // giving up on the listing there capped this at 0.5, though 1 is within the max loss.
      const entries = [
        { id: 'far', price: at(95), size: 2, bracket: at(80.25) },
        { id: 'near', price: at(99), size: 1, bracket: at(98.25) },
        { id: 'mid', price: at(97), size: 1, bracket: at(88.25) },
      ];
      const book = enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 116 },
        positions: [openPosition(side, 2, 100, market)],
        orders: [
          stopOrder(side, at(93), 0, { id: 'fullStop', extra: { stopScope: OrderStopScope.Position } }),
          ...entries.map(({ id, price, size, bracket }) => limitEntry(side, price, size, { id, stopLoss: bracket })),
        ],
        farthestBrackets: record(side, at(80.25)),
      });
      const decision = decide(
        book,
        isLong ? marketBuy(100, 3, { attachedStop: at(94) }) : marketSell(100, 3, { attachedStop: at(94) }),
      );
      const truthAt = (admitted: number) =>
        Math.max(
          ...Array.from({ length: admitted / 0.5 }, (_, i) => (i + 1) * 0.5).flatMap((opened) =>
            ([false, 'brackets', 'all'] as const).map(
              (dropOnFlat) =>
                walkVenue({
                  isLong,
                  fee: 0,
                  buffer: 0,
                  held: [
                    { size: 2, price: 100, id: 'held' },
                    { size: opened, price: 100, id: 'opening' },
                  ],
                  stops: [{ price: at(93), exit: at(93), size: 'whole', position: true }],
                  brackets: [{ price: at(94), size: opened }],
                  entries,
                  mode: 'wholeStops',
                  mixed: true,
                  partial: 0.5,
                  cancellable: true,
                  dropOnFlat,
                }).loss,
            ),
          ),
        );
      expect(decision).toMatchObject({ kind: 'cap', availableSize: 1 });
      expect(truthAt(1)).toBeLessThanOrEqual(116);
      expect(truthAt(1.5)).toBeGreaterThan(116);
    });

    it(`${side}: a farther stop passes where each outcome after is matched by some outcome before, not all by one`, () => {
      const [from, to] = [at(84), at(80)];
      const entry = { id: 'entry', price: at(99), size: 2, bracket: at(85.25) };
      const position = { extra: { stopScope: OrderStopScope.Position } };
      const book = enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 18 },
        positions: [openPosition(side, 1, 100, market)],
        orders: [
          stopOrder(side, from, 0, { id: 'full', ...position }),
          stopOrder(side, at(87.5), 2, { id: 'sized', ...position }),
          limitEntry(side, entry.price, entry.size, { id: entry.id, stopLoss: entry.bracket }),
        ],
        farthestBrackets: record(side, entry.bracket),
      });
      const truthAt = (full: number) =>
        Math.max(
          ...([false, 'brackets', 'all'] as const).map(
            (dropOnFlat) =>
              walkVenue({
                isLong,
                fee: 0,
                buffer: 0,
                held: [{ size: 1, price: 100, id: 'held' }],
                stops: [
                  { price: full, exit: full, size: 'whole', position: true },
                  { price: at(87.5), exit: at(87.5), size: 2, position: true },
                ],
                brackets: [],
                entries: [entry],
                mode: 'wholeStops',
                mixed: true,
                partial: 0.5,
                cancellable: true,
                dropOnFlat,
              }).loss,
          ),
        );
      expect(truthAt(from)).toBe(42.25);
      expect(truthAt(to)).toBe(42.25);
      const edit = { orderId: 'full', fromPrice: from, toPrice: to, reduceOnly: true };
      expect(decideStopEdit(book, side, edit, 'refuse')).toEqual({ kind: 'allow' });
    });

    it(`${side}: with a stop on every entry the gate's admission holds in every world, partial fills and cancels included`, () => {
      const book = enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 130 },
        orders: [
          stopOrder(side, at(90), 0, { id: 'fullStop', extra: { stopScope: OrderStopScope.Position } }),
          limitEntry(side, at(88), 1, { id: 'full', stopLoss: at(75) }),
          limitEntry(side, at(86), 1, { id: 'late', stopLoss: at(70) }),
        ],
        farthestBrackets: record(side, at(75)),
        extraEntries: [{ side: entrySide, price: 100, nativeSize: 2, marketFilled: true, stop: at(86), filled: true }],
      });
      const decision = decide(
        book,
        isLong ? marketBuy(100, 2, { attachedStop: at(85) }) : marketSell(100, 2, { attachedStop: at(85) }),
      );
      expect(decision).toMatchObject({ kind: 'cap', availableSize: 1, committedLoss: 94 });
      const truthAt = (admitted: number) => {
        let truth = 0;
        for (const opened of [0, 0.5, admitted])
          for (const dropOnFlat of ['brackets', 'all', false] as const)
            truth = Math.max(
              truth,
              walkVenue({
                isLong,
                fee: 0,
                buffer: 0,
                held: [
                  { size: 2, price: 100, id: 'heard' },
                  { size: opened, price: 100, id: 'opening' },
                ],
                stops: [{ price: at(90), exit: at(90), size: 'whole', position: true }],
                brackets: [{ price: at(86), size: 2 }, ...(opened > 0 ? [{ price: at(85), size: opened }] : [])],
                allBracketOrders: true,
                entries: [
                  { id: 'full', price: at(88), size: 1, bracket: at(75) },
                  { id: 'late', price: at(86), size: 1, bracket: at(70) },
                ],
                mode: 'wholeStops',
                mixed: true,
                partial: 0.5,
                cancellable: true,
                dropOnFlat,
              }).loss,
            );
        return truth;
      };
      // the admitted lot holds in every world, the surviving Partial's included; one lot more would not
      expect(truthAt(1)).toBe(124);
      expect(truthAt(1.5)).toBe(139);
    });
  }
});

describe('TEAL-695: independent venue worlds for newly modelled closer edits', () => {
  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    const stop = (price: number, size: number | 'whole'): VenueStop => ({ price: at(price), exit: at(price), size });
    const worlds = (
      stops: readonly VenueStop[],
      entries: readonly VenueEntry[],
      mode: 'perOrder' | 'wholeStops' | 'everyStop',
      dropOnFlat: false | 'brackets' | 'all',
    ) => {
      let worst = -Infinity;
      for (let mask = 0; mask < 1 << entries.length; mask++)
        worst = Math.max(
          worst,
          walkVenue({
            isLong,
            fee: 0,
            buffer: 0,
            held: [{ id: 'held', size: 1, price: 100 }],
            stops,
            entries: entries.filter((_, i) => mask & (1 << i)),
            mode,
            dropOnFlat,
          }).loss,
        );
      return worst;
    };
    it(`${side}: each single-term bracket scope and flat-drop world loses no more than before`, () => {
      const entries = [{ id: 'entry', size: 0.5, price: at(85), bracket: at(60) }];
      for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const)
        for (const drop of [false, 'brackets', 'all'] as const) {
          const before = worlds([stop(70, 2)], entries, mode, drop);
          const after = worlds([stop(85, 2)], entries, mode, drop);
          expect(after).toBeLessThanOrEqual(Math.max(5, before));
        }
    });
    it(`${side}: immediate events include stop-first and fill-first outcomes, and expose a real strand`, () => {
      const pending = { id: 'pending', size: 0.5, price: 100, at: 100 };
      const entry = { id: 'entry', size: 0.5, price: at(95), bracket: at(80) };
      const before = [stop(100, 'whole'), stop(90, 'whole')];
      const after = [stop(100, 'whole'), stop(96, 'whole')];
      expect(worlds(before, [pending, entry], 'perOrder', false)).toBe(7.5);
      expect(worlds(after, [pending, entry], 'perOrder', false)).toBe(9.5);
      for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const)
        for (const drop of [false, 'brackets', 'all'] as const)
          expect(worlds(after, [pending, entry], mode, drop)).toBeLessThanOrEqual(
            Math.max(20, worlds(before, [pending, entry], mode, drop)),
          );
      const bare = { id: entry.id, size: entry.size, price: entry.price };
      expect(Number.isFinite(worlds(before, [pending, bare], 'perOrder', false))).toBe(true);
      expect(worlds(after, [pending, bare], 'perOrder', false)).toBe(Infinity);
    });
  }
});

describe('TEAL-801: sends landing late, after price crossed their level', () => {
  const MODES = ['perOrder', 'wholeStops', 'everyStop'] as const;

  const DROPS = [false, 'brackets', 'all'] as const;

  type LateWorld = {
    isLong: boolean;
    held: readonly VenueLot[];
    stops: readonly VenueStop[];
    /** Rows rest at the venue: price reaches them in the matching engine's order, never late. */
    rows: readonly VenueEntry[];
    /** Sends in flight: each lands at its own walk point or after any later event, then fills at its own terms. */
    sends: readonly VenueEntry[];
    /** Where a send may land: every stop and bracket price either book of a comparison holds. */
    points: readonly number[];
    lossLimit?: number;
  };

  /**
   * The venue's worst loss where every send in flight may land late (TEAL-801). A late limit fills at its terms or
   * better, so it is walked filling at its own price once the walk has passed any later stop or bracket, or every one
   * of them; its own bracket attaches at the fill and fires at once where price already passed it (the rebound world,
   * which bounds the marketable fill). Each send may still never fill, as in the in-time worlds.
   */
  const lateWorst = ({ isLong, held, stops, rows, sends, points, lossLimit }: LateWorld, late = true) => {
    const after = (a: number, b: number) => (isLong ? a < b : a > b);
    const prices = [...points, ...sends.map((send) => send.price)];
    const beyond = isLong ? Math.min(...prices) - 1 : Math.max(...prices) + 1;
    const landings = sends.map((send) => {
      const own = send.at ?? send.price;
      return late ? [own, ...new Set(points.filter((point) => after(point, own))), beyond] : [own];
    });
    let worst = -Infinity;
    const settled = () => worst === Infinity || (lossLimit !== undefined && worst > lossLimit);
    const choose = (i: number, chosen: VenueEntry[]): void => {
      if (settled()) return;
      if (i < sends.length) {
        for (const at of landings[i]) choose(i + 1, [...chosen, { ...sends[i], at }]);
        return;
      }
      for (const mode of MODES)
        for (const dropOnFlat of DROPS) {
          if (settled()) return;
          const entries = [...rows, ...chosen];
          worst = Math.max(
            worst,
            walkVenue({
              isLong,
              fee: 0,
              buffer: 0,
              held,
              stops,
              entries,
              mode,
              dropOnFlat,
              partial: 0.5,
              cancellable: true,
              lossOnly: true,
              lossLimit,
            }).loss,
          );
        }
    };
    choose(0, []);
    return worst;
  };

  const market = { ...LINEAR_BTCUSDT, takerFee: 0, precision: { amount: 0.5, price: 0.5 } };

  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
    const venueStop = (price: number, size: number | 'whole'): VenueStop => ({
      price: at(price),
      exit: at(price),
      size,
    });
    const held = [{ id: 'held', size: 1, price: 100 }];
    const book = () =>
      enforcedRiskBook({
        market,
        bufferBps: 0,
        referencePrice: 100,
        maxLoss: { kind: 'amount', value: 30 },
        positions: [openPosition(side, 1, 100, market)],
        orders: [stopOrder(side, at(90), 0, { id: 'stop' })],
      });

    it(`${side}: a stopless send landing after the stop that covered it fired is stranded; its own stop bounds it`, () => {
      // long 1 @ 100, whole stop at 90, a buy for 1 at 95 in flight: in time the stop closes both (15)
      const world = (bracket?: number): LateWorld => ({
        isLong,
        held,
        stops: [venueStop(90, 'whole')],
        rows: [],
        sends: [{ id: 'send', size: 1, price: at(95), ...(bracket === undefined ? {} : { bracket: at(bracket) }) }],
        points: [at(90)],
      });
      expect(lateWorst(world(), false)).toBe(15);
      expect(lateWorst(world())).toBe(Infinity);
      // its bracket attaches at the fill, so it loses no more late than in time (35 replacing every stop)
      expect(lateWorst(world(80), false)).toBe(35);
      expect(lateWorst(world(80))).toBe(35);
    });

    it(`${side}: the gate sends every resting opening with its own stop, so no landing strands it`, () => {
      const resting = { side: entrySide, legs: [{ price: at(95), nativeSize: 1, marketFilled: false }] };
      expect(enforceOpeningRisk(book(), resting, 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 1, bracketStop: at(90) }],
      });
      // where the host cannot attach one, the resting opening is refused rather than sent stopless
      expect(decideEnforcedRisk({ ...book(), attachedStopOnResting: false }, resting)).toMatchObject({
        kind: 'refuse',
        reason: 'restingNeedsStop',
      });
      const world: LateWorld = {
        isLong,
        held,
        stops: [venueStop(90, 'whole')],
        rows: [],
        sends: [{ id: 'send', size: 1, price: at(95), bracket: at(90) }],
        points: [at(90)],
      };
      expect(lateWorst(world, false)).toBe(15);
      expect(lateWorst(world)).toBe(15);
    });

    it(`${side}: a stopless market send riding the position's stops relies on landing before they fire`, () => {
      // the documented at-once premise: the gate admits it with no stop, part of the position before anything fires
      const add = { side: entrySide, legs: [{ price: 100, nativeSize: 1, marketFilled: true }] };
      expect(enforceOpeningRisk(book(), add, 'refuse')).toMatchObject({
        send: true,
        sends: [{ nativeSize: 1, bracketStop: null }],
      });
      const world = (bracket?: number): LateWorld => ({
        isLong,
        held,
        stops: [venueStop(90, 'whole')],
        rows: [],
        sends: [
          { id: 'add', size: 1, price: 100, at: 100, ...(bracket === undefined ? {} : { bracket: at(bracket) }) },
        ],
        points: [at(90)],
      });
      expect(lateWorst(world(), false)).toBe(20);
      // landing after the stop fired, it holds the position with nothing to close it: a premise, not a listed world
      expect(lateWorst(world())).toBe(Infinity);
      // sent with its own stop, it is bounded wherever it lands
      expect(decideEnforcedRisk(book(), { ...add, attachedStop: at(90) }).kind).toBe('fits');
      expect(lateWorst(world(90))).toBe(20);
    });
  }

  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    it(`${side}: TEAL-695's crossing beside an immediate stop and an at-once fill holds late where the fill has a stop`, () => {
      // the TEAL-695 book: a whole stop past the market, the edited whole stop 90 -> 96 across a bracketed row at 95,
      // and a market fill for 0.5 in flight
      const crossing = (riderStop: number | null) => {
        const book = enforcedRiskBook({
          market,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 20 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(101), 0, { id: 'immediate' }),
            stopOrder(side, at(90), 0, { id: 'edit' }),
            limitEntry(side, at(95), 0.5, { id: 'entry', stopLoss: at(80) }),
          ],
          extraEntries: [
            {
              side: isLong ? OrderSide.Buy : OrderSide.Sell,
              price: 100,
              nativeSize: 0.5,
              marketFilled: true,
              stop: riderStop,
            },
          ],
        });
        return { ...book, bracketStopOf: () => at(80) };
      };
      const world = (edit: number, riderStop: number | null): LateWorld => ({
        isLong,
        held: [{ id: 'held', size: 1, price: 100 }],
        stops: [
          { price: at(100), exit: at(100), size: 'whole' },
          { price: at(edit), exit: at(edit), size: 'whole' },
        ],
        rows: [{ id: 'entry', size: 0.5, price: at(95), bracket: at(80) }],
        sends: [{ id: 'rider', size: 0.5, price: 100, at: 100, ...(riderStop === null ? {} : { bracket: riderStop }) }],
        points: [at(90), at(96), at(80)],
      });
      const edit = { orderId: 'edit', fromPrice: at(90), toPrice: at(96), reduceOnly: true };
      // stopless, as the gate sends a market rider: the edit is admitted on the at-once premise, and a late landing
      // strands the rider before the edit as after it, so the edit raises no late worst case
      expect(decideStopEdit(crossing(null), side, edit, 'refuse').kind).toBe('allow');
      expect(lateWorst(world(90, null))).toBe(Infinity);
      expect(lateWorst(world(96, null))).toBe(Infinity);
      // with its own stop, every late landing stays within the larger of the max loss and the worst before
      expect(decideStopEdit(crossing(at(80)), side, edit, 'refuse').kind).toBe('allow');
      const before = lateWorst(world(90, at(80)));
      expect(Number.isFinite(before)).toBe(true);
      expect(lateWorst(world(96, at(80)))).toBeLessThanOrEqual(Math.max(20, before));
    });
  }

  // Landing fixtures from #4396, replayed on this oracle: long 1 @ 100, whole stop 70 -> 85, a send for 0.5 in flight.
  for (const side of [LONG, SHORT]) {
    const isLong = side === LONG;
    const at = (price: number) => (isLong ? price : 200 - price);
    for (const { name, price, marketFilled, own, fallback, losses } of [
      // losses are [before, after] the edit, landing in time, between the two triggers, and past both
      { name: 'limit', price: 90, marketFilled: false, losses: [[40, 17.5], [40, Infinity], [Infinity, Infinity]] },
      { name: 'limit', price: 90, marketFilled: false, fallback: 20, losses: [[40, 17.5], [40, 50], [65, 50]] },
      { name: 'limit', price: 90, marketFilled: false, own: 60, losses: [[40, 17.5], [40, 30], [45, 30]] },
      { name: 'market', price: 100, marketFilled: true, losses: [[45, 22.5], [45, Infinity], [Infinity, Infinity]] },
      { name: 'market', price: 100, marketFilled: true, fallback: 20, losses: [[45, 22.5], [45, 55], [70, 55]] },
      { name: 'market', price: 100, marketFilled: true, own: 60, losses: [[45, 22.5], [45, 35], [50, 35]] },
    ] as { name: string; price: number; marketFilled: boolean; own?: number; fallback?: number; losses: number[][] }[]) {
      const protection = own ? 'its own stop' : fallback ? 'a standing fallback stop' : 'no other stop';
      it(`${side}: a ${name} send with ${protection} can miss the closer stop, never raising the worst landing`, () => {
        const loss = (stop: number, landing: number) =>
          walkVenue({
            isLong,
            fee: 0,
            buffer: 0,
            held: [{ id: 'held', size: 1, price: 100 }],
            stops: [stop, ...(fallback ? [fallback] : [])].map((trigger) => ({
              price: at(trigger),
              exit: at(trigger),
              size: 'whole',
            })),
            entries: [
              { id: 'send', size: 0.5, price: at(price), at: at(landing), ...(own ? { bracket: at(own) } : {}) },
            ],
            mode: 'perOrder',
            partial: 0.5,
          }).loss;
        const landed = [price, 80, 60].map((landing) => [loss(70, landing), loss(85, landing)]);
        expect(landed).toEqual(losses);
        // stopless, the landing between the triggers loses more after the edit; with its own stop none does
        expect(landed[1][1] > landed[1][0]).toBe(own === undefined);
        const worst = (i: number) => Math.max(...landed.map((pair) => pair[i]));
        expect(worst(1)).toBeLessThanOrEqual(worst(0));

        const book = enforcedRiskBook({
          market,
          bufferBps: 0,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 1, 100, market)],
          orders: [
            stopOrder(side, at(70), 0, { id: 'edit' }),
            ...(fallback ? [stopOrder(side, at(fallback), 0, { id: 'fallback' })] : []),
          ],
          extraEntries: [
            {
              id: 'send',
              side: isLong ? OrderSide.Buy : OrderSide.Sell,
              price: at(price),
              nativeSize: 0.5,
              marketFilled,
              stop: own ? at(own) : null,
            },
          ],
        });
        const edit = { orderId: 'edit', fromPrice: at(70), toPrice: at(85), reduceOnly: true };
        for (const mode of ['refuse', 'snap'] as const) expect(decideStopEdit(book, side, edit, mode).kind).toBe('allow');
      });
    }
  }

  // Long-space books mirrored by `at`; every size is one indivisible lot or two.
  const generate = (run: number, seed: number) => {
    const random = seededRandom(run + seed);
    const pick = (n: number) => Math.floor(random() * n);
    const isLong = random() < 0.5;
    const at = (price: number) => (isLong ? price : 200 - price);
    const bracketPast = (price: number) => price - (1 + pick(40)) * 0.5;
    const entryAt = (id: string, size: number) => {
      const price = 60 + pick(79) * 0.5;
      return { id, price, size, bracket: bracketPast(price) };
    };
    return {
      random,
      pick,
      isLong,
      side: isLong ? LONG : SHORT,
      at,
      entrySide: isLong ? OrderSide.Buy : OrderSide.Sell,
      maxLoss: [5, 10, 20, 40][pick(4)],
      heldSize: [0.5, 1, 1.5][pick(3)],
      editSize: random() < 0.5 ? 0 : [0.5, 1, 1.5, 2][pick(4)],
      from: 70 + pick(50) * 0.5,
      far: random() < 0.5 ? 50 + pick(30) * 0.5 : undefined,
      sized: random() < 0.3 ? { price: 60 + pick(70) * 0.5, size: [0.5, 1][pick(2)] } : undefined,
      immediate: random() < 0.15,
      reservations: Array.from({ length: 1 + pick(2) }, (_, i) => entryAt(`r${i}`, random() < 0.8 ? 0.5 : 1)),
      row: random() < 0.3 ? entryAt('row', 0.5) : undefined,
      rider: random() < 0.25 ? { id: 'rider', price: 100, size: 0.5, bracket: bracketPast(100) } : undefined,
    };
  };

  type Generated = ReturnType<typeof generate>;

  const bookOf = (g: Generated, edit: number) =>
    enforcedRiskBook({
      market,
      bufferBps: 0,
      referencePrice: 100,
      maxLoss: { kind: 'amount', value: g.maxLoss },
      positions: [openPosition(g.side, g.heldSize, 100, market)],
      orders: [
        stopOrder(g.side, g.at(edit), g.editSize, { id: 'edit' }),
        ...(g.far === undefined ? [] : [stopOrder(g.side, g.at(g.far), 0, { id: 'far' })]),
        ...(g.sized ? [stopOrder(g.side, g.at(g.sized.price), g.sized.size, { id: 'sized' })] : []),
        ...(g.immediate ? [stopOrder(g.side, g.at(101), 0, { id: 'immediate' })] : []),
        ...(g.row
          ? [limitEntry(g.side, g.at(g.row.price), g.row.size, { id: 'row', stopLoss: g.at(g.row.bracket) })]
          : []),
      ],
      extraEntries: [
        ...g.reservations.map((entry) => ({
          id: entry.id,
          side: g.entrySide,
          price: g.at(entry.price),
          nativeSize: entry.size,
          marketFilled: false,
          stop: g.at(entry.bracket),
        })),
        ...(g.rider
          ? [
              {
                id: g.rider.id,
                side: g.entrySide,
                price: 100,
                nativeSize: g.rider.size,
                marketFilled: true,
                stop: g.at(g.rider.bracket),
              },
            ]
          : []),
      ],
    });

  const worldOf = (g: Generated, edit: number, points: readonly number[], extra: readonly VenueEntry[] = []) => {
    const stop = (price: number, size: number | 'whole'): VenueStop => ({
      price: g.at(price),
      exit: g.at(price),
      size,
    });
    const entry = ({ id, price, size, bracket }: { id: string; price: number; size: number; bracket: number }) => ({
      id,
      price: g.at(price),
      size,
      bracket: g.at(bracket),
    });
    return {
      isLong: g.isLong,
      held: [{ id: 'held', size: g.heldSize, price: 100 }],
      stops: [
        stop(edit, g.editSize === 0 ? 'whole' : g.editSize),
        ...(g.far === undefined ? [] : [stop(g.far, 'whole')]),
        ...(g.sized ? [stop(g.sized.price, g.sized.size)] : []),
        // past the market it fires at once, at the market
        ...(g.immediate ? [stop(100, 'whole')] : []),
      ],
      rows: g.row ? [entry(g.row)] : [],
      sends: [...g.reservations.map(entry), ...(g.rider ? [{ ...entry(g.rider), at: 100 }] : []), ...extra],
      points,
    } satisfies LateWorld;
  };

  const pointsOf = (g: Generated, ...extra: number[]) =>
    [
      ...extra,
      g.far,
      g.sized?.price,
      g.immediate ? 100 : undefined,
      g.row?.bracket,
      g.rider?.bracket,
      ...g.reservations.map((entry) => entry.bracket),
    ].flatMap((price) => (price === undefined ? [] : [g.at(price)]));

  const longSpace = (g: Generated, price: number) => (g.isLong ? price : 200 - price);

  const EDIT_RUNS = Number(process.env.TEAL_801_EDIT_RUNS ?? 100);

  it(
    'property: an admitted stop edit beside sends landing late keeps the venue within the larger of the max loss and its loss before',
    {
      timeout: process.env.TEAL_801_EDIT_RUNS ? 1_800_000 : 300_000,
      meta: {
        testBudget: {
          runsEnv: 'TEAL_801_EDIT_RUNS',
          reason: 'Late-landing stop-edit venue-world sweep beyond the routine 100 books.',
        },
      },
    },
    () => {
      // Closer edits beside independent single-term resting reservations (TEAL-695), market riders with their own
      // stop, rows, sized ladders and stops past the market; farther edits too. Every send in flight carries its own
      // stop, as the gate sends them. In time and late, an admitted edit keeps the venue within the larger of the max
      // loss and the worst before it.
      const SEED = Number(process.env.TEAL_801_EDIT_SEED ?? 8_010_001);
      let admittedCloser = 0;
      let checkedLate = 0;
      for (let run = 0; run < EDIT_RUNS; run++) {
        const g = generate(run, SEED);
        const closer = g.random() < 0.75;
        const to = closer
          ? g.from + (1 + g.pick(Math.round((99.5 - g.from) / 0.5))) * 0.5
          : g.from - (1 + g.pick(20)) * 0.5;
        const book = bookOf(g, g.from);
        for (const mode of ['refuse', 'snap'] as const) {
          const decision = decideStopEdit(
            book,
            g.side,
            { orderId: 'edit', fromPrice: g.at(g.from), toPrice: g.at(to), reduceOnly: true },
            mode,
          );
          if (decision.kind === 'refuse') continue;
          if (decision.kind === 'snap' && decision.nativeSize !== undefined && decision.nativeSize !== g.editSize)
            continue;
          const landed = decision.kind === 'snap' ? longSpace(g, decision.price) : to;
          if (landed > g.from) admittedCloser++;
          const points = pointsOf(g, g.from, landed);
          const label = `run ${run} ${g.side} ${mode} ${g.from} -> ${landed}: ${JSON.stringify(g)}`;
          for (const late of [false, true]) {
            const before = lateWorst(worldOf(g, g.from, points), late);
            if (before === Infinity) continue;
            if (late) checkedLate++;
            const limit = Math.max(g.maxLoss, before) + 1e-9;
            const worst = lateWorst({ ...worldOf(g, landed, points), lossLimit: limit }, late);
            expect(worst, `${late ? 'late' : 'in time'} ${label}`).toBeLessThanOrEqual(limit);
          }
        }
      }
      expect(admittedCloser).toBeGreaterThan(EDIT_RUNS / 10);
      expect(checkedLate).toBeGreaterThan(EDIT_RUNS / 5);
    },
  );

  const OPEN_RUNS = Number(process.env.TEAL_801_OPEN_RUNS ?? 300);

  it(
    'property: an admitted opening beside sends landing late, itself landing late, stays within the max loss',
    {
      timeout: process.env.TEAL_801_OPEN_RUNS ? 1_800_000 : 300_000,
      meta: {
        testBudget: {
          runsEnv: 'TEAL_801_OPEN_RUNS',
          reason: 'Late-landing opening venue-world sweep beyond the routine 300 books.',
        },
      },
    },
    () => {
      // A resting opening (with the stop the host attaches, or the trader's own) or a market opening with its own
      // stop, beside the same books, sized by the gate. In time and late, the admitted size keeps the venue within the
      // larger of the max loss and the worst before it.
      const SEED = Number(process.env.TEAL_801_OPEN_SEED ?? 8_010_501);
      let resting = 0;
      let atOnce = 0;
      for (let run = 0; run < OPEN_RUNS; run++) {
        const generated = generate(run, SEED);
        // headroom past what the book before already commits, so most openings reach the walk
        const committed = readEnforcedRiskBudget(
          bookOf({ ...generated, maxLoss: 1e9 }, generated.from),
          generated.side,
        );
        if (!committed || !Number.isFinite(committed.committedLoss)) continue;
        const g = { ...generated, maxLoss: committed.committedLoss + [0.5, 2, 5, 10, 20][generated.pick(5)] };
        const book = bookOf(g, g.from);
        const marketOrder = g.random() < 0.35;
        const price = marketOrder ? 100 : 70 + g.pick(59) * 0.5;
        const own = marketOrder || g.random() < 0.5 ? price - (1 + g.pick(40)) * 0.5 : undefined;
        const candidate = {
          side: g.entrySide,
          legs: [{ price: g.at(price), nativeSize: [0.5, 1][g.pick(2)], marketFilled: marketOrder }],
          ...(own === undefined ? {} : { attachedStop: g.at(own) }),
        };
        const outcome = enforceOpeningRisk(book, candidate, 'cap');
        if (!outcome.send) continue;
        const sent = outcome.sends.find((part) => part.reserve === 'send');
        if (!sent || sent.nativeSize <= 0) continue;
        // every part the gate sends here carries its own stop
        expect(typeof sent.bracketStop).toBe('number');
        if (typeof sent.bracketStop !== 'number') continue;
        if (marketOrder) atOnce++;
        else resting++;
        const bracket = longSpace(g, sent.bracketStop);
        const send: VenueEntry = {
          id: 'candidate',
          price: g.at(price),
          size: sent.nativeSize,
          bracket: g.at(bracket),
          ...(marketOrder ? { at: 100 } : {}),
        };
        const points = pointsOf(g, g.from, bracket);
        const label = `run ${run} ${g.side} ${JSON.stringify(candidate)} ${JSON.stringify(sent)}: ${JSON.stringify(g)}`;
        for (const late of [false, true]) {
          // a book already over may stay so; the opening is held to the larger
          const limit = Math.max(g.maxLoss, lateWorst(worldOf(g, g.from, points), false)) + 1e-9;
          const worst = lateWorst({ ...worldOf(g, g.from, points, [send]), lossLimit: limit }, late);
          expect(worst, `${late ? 'late' : 'in time'} ${label}`).toBeLessThanOrEqual(limit);
        }
      }
      expect(resting).toBeGreaterThan(OPEN_RUNS / 10);
      expect(atOnce).toBeGreaterThan(0);
    },
  );
});

describe('TEAL-551: the unbounded trade warning', () => {
  const heardFill = {
    side: OrderSide.Buy,
    price: 59_950,
    nativeSize: 0.01,
    filled: true as const,
    stop: null,
    marketFilled: true,
  };

  const fillEntry = { side: OrderSide.Buy, price: 59_950, nativeSize: 0.01, filled: true };

  const fillText = 'The fill buy 0.01 at 59950 may be left without a stop loss.';

  const fillRecovery = 'To protect the trade, add a readable stop loss for the unprotected size.';

  it('names a heard fill as left without a stop loss, to protect rather than cancel', () => {
    // flat with only a planned stop, a fill the position does not hold yet has no stop of its own
    const book = enforcedRiskBook({ plannedStops: { long: 59_000 }, extraEntries: [heardFill] });
    expect(readEnforcedRiskBudget(book, LONG)).toMatchObject({ committedLoss: Infinity, stopState: 'planned' });
    expect(readEnforcedRiskBudget(book, LONG)?.warning).toEqual({
      message: `The trade is still unbounded. ${fillText} ${fillRecovery}`,
      messageInfo: { kind: 'unboundedTrade', params: { entries: [fillEntry] } },
      entries: [fillEntry],
    });
  });

  it('names resting entries before fills, with the fill recovery covering both', () => {
    const resting = { orderId: 'u1', side: OrderSide.Buy, price: 59_500, nativeSize: 0.02 };
    const book = {
      ...enforcedRiskBook({
        plannedStops: { long: 59_000 },
        orders: [limitEntry(LONG, 59_500, 0.02, { id: 'u1' })],
        extraEntries: [heardFill],
      }),
      bracketStopOf: () => null,
    };
    expect(readEnforcedRiskBudget(book, LONG)?.warning).toEqual({
      // a stop on u1 alone leaves the fill unprotected, so the gate admits no add and none is offered
      message: `The trade is still unbounded. The resting entry buy 0.02 at 59500 may fill without a stop loss. ${fillText} ${fillRecovery} Cancel the resting entry.`,
      messageInfo: { kind: 'unboundedTrade', params: { entries: [resting, fillEntry] } },
      entries: [resting, fillEntry],
    });
  });

  // long 1 @ 100 stopped at 95, max loss 100: a stopless buy at 90 fills past the stop, and its own stop bounds it
  const stranded = (entries: readonly Order[]) => ({
    ...enforcedRiskBook({
      maxLoss: { kind: 'amount', value: 100 },
      referencePrice: 100,
      positions: [openPosition(LONG, 1, 100)],
      orders: [stopOrder(LONG, 95, 0, { id: 'stop' }), ...entries],
      farthestBrackets: { long: 85 },
    }),
    // a row with no stop is known to have none
    bracketStopOf: (order: Order) => (order.stopLoss === undefined ? null : undefined),
  });

  const entryAt = (id: string, price: number) => ({ orderId: id, side: OrderSide.Buy, price, nativeSize: 1 });

  for (const side of [LONG, SHORT]) {
    it(`${side}: offers an entry stop only where the host's own amend is admitted, and the add bounds the trade`, () => {
      // the stranded book, mirrored, its entry reserved known stopless as the host holds it; the host sends the add
      // through reserveAmend, and while it is unanswered the entry may still have no stop (review A of #4283)
      const isLong = side === LONG;
      const at = (price: number) => (isLong ? price : 200 - price);
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      const ACCOUNT = 'teal-551';
      const SYMBOL = 'BTCUSDT';
      const base = enforcedRiskBook({
        maxLoss: { kind: 'amount', value: 100 },
        referencePrice: 100,
        positions: [openPosition(side, 1, 100)],
        orders: [stopOrder(side, at(95), 0, { id: 'stop' }), limitEntry(side, at(90), 1, { id: 'u1' })],
        farthestBrackets: isLong ? { long: at(85) } : { short: at(85) },
      });
      const reserved = reserveRestingEntries(NO_RESERVATIONS, base, ACCOUNT, SYMBOL, { at: 0, hedged: false });
      const state = { ...reserved, sends: reserved.sends.map((held) => ({ ...held, bracketStop: null })) };
      const toStop = at(89.9);
      const pending = reserveAmend(state, {
        amendId: 'add-stop',
        venueOrderId: 'u1',
        account: ACCOUNT,
        symbol: SYMBOL,
        side: entrySide,
        leg: 'net',
        price: at(90),
        marketFilled: false,
        nativeFilled: 0,
        nativeRemaining: 1,
        bracketStop: toStop,
      });
      const u1 = { orderId: 'u1', side: entrySide, price: at(90), nativeSize: 1 };
      for (const proven of [false, true]) {
        const book: EnforcedRiskBook = proven
          ? { ...base, entryStopReplacementOf: () => ({ scope: 'order', replacesPrevious: true }) }
          : base;
        const gated = (ledger: EnforcedRiskReservations) => withReservations(book, ledger, ACCOUNT, SYMBOL);
        const decision = decideEntryStopAmend(gated(state), gated(pending), side, { orderId: 'u1', toStop });
        // the advice offers the add exactly where the host's amend passes
        expect(decision.kind).toBe(proven ? 'allow' : 'refuse');
        expect(readEnforcedRiskBudget(gated(state), side)).toMatchObject({
          committedLoss: Infinity,
          warning: unboundedWarning([proven ? { ...u1, addStopAt: toStop } : u1]),
        });
      }
      expect(unboundedWarning([{ ...u1, addStopAt: toStop }]).message).toBe(
        `The trade is still unbounded. The resting entry ${entrySide} 1 at ${at(90)} may fill without a stop loss. To protect the trade, cancel it, or add a stop loss at ${toStop}.`,
      );
      // confirmed, the add bounds the trade within the max loss
      const added = {
        ...base,
        orders: base.orders.map((order) => (order.id === 'u1' ? { ...order, stopLoss: toStop } : order)),
      };
      expect(readEnforcedRiskBudget(added, side)?.committedLoss).toBeLessThanOrEqual(100);
    });
  }

  for (const side of [LONG, SHORT]) {
    it(`${side}: a reserved layer of an order whose cancel is in flight is waited on with it, never named to cancel`, () => {
      // review of 76a5cf3c: the layer carries no id of its own, so its order is read through its reservation
      const isLong = side === LONG;
      const at = (price: number) => (isLong ? price : 200 - price);
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      const ACCOUNT = 'teal-551';
      const SYMBOL = 'BTCUSDT';
      const base = {
        ...enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 100 },
          referencePrice: 100,
          positions: [openPosition(side, 1, 100)],
          orders: [stopOrder(side, at(95), 0, { id: 'stop' }), limitEntry(side, at(90), 1, { id: 'u1' })],
          farthestBrackets: isLong ? { long: at(85) } : { short: at(85) },
        }),
        bracketStopOf: (order: Order) => (order.id === 'u1' ? null : undefined),
      };
      const reserved = reserveRestingEntries(NO_RESERVATIONS, base, ACCOUNT, SYMBOL, { at: 0, hedged: false });
      const state = { ...reserved, sends: reserved.sends.map((held) => ({ ...held, bracketStop: null })) };
      const moved = reserveAmend(state, {
        amendId: 'move',
        venueOrderId: 'u1',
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
      const withStatus = (status: OrderStatus) =>
        withReservations(
          { ...base, orders: base.orders.map((order) => (order.id === 'u1' ? { ...order, status } : order)) },
          moved,
          ACCOUNT,
          SYMBOL,
        );
      const row = { orderId: 'u1', side: entrySide, price: at(90), nativeSize: 1 };
      const layer = { orderId: 'u1', side: entrySide, price: at(89), nativeSize: 1 };
      const leaving = [
        { ...row, cancelling: true },
        { ...layer, cancelling: true },
      ];
      expect(readEnforcedRiskBudget(withStatus(OrderStatus.Canceling), side)?.warning).toEqual({
        message: `The trade is still unbounded. The entries ${entrySide} 1 at ${at(90)} and ${entrySide} 1 at ${at(89)} are being cancelled and may fill before the cancels land; wait for them.`,
        messageInfo: { kind: 'unboundedTrade', params: { entries: leaving } },
        entries: leaving,
      });
      // still open, the layer names its order beside the row
      expect(readEnforcedRiskBudget(withStatus(OrderStatus.Open), side)?.warning?.entries).toEqual([row, layer]);
    });
  }

  for (const side of [LONG, SHORT]) {
    it(`${side}: a proven replacement never admits an entry stop while positions are unloaded`, () => {
      // review B of #4283: the replacement path priced a flat book where the strict path refused `unknownSize`
      const at = (price: number) => (side === LONG ? price : 200 - price);
      const book = (loaded: boolean): EnforcedRiskBook => ({
        ...enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 10 },
          bufferBps: 0,
          market: { ...LINEAR_BTCUSDT, takerFee: 0 },
          referencePrice: 100,
          positions: loaded ? [openPosition(side, 1, 100)] : [],
          positionsLoaded: loaded,
          orders: [stopOrder(side, at(80)), limitEntry(side, at(90), 1, { id: 'unknown' })],
          farthestBrackets: {},
        }),
        entryStopReplacementOf: () => ({ scope: 'order', replacesPrevious: true }),
      });
      const edit = { orderId: 'unknown', toStop: at(85) };
      expect(decideEntryStopAmend(book(true), book(true), side, edit)).toMatchObject({
        kind: 'refuse',
        reason: 'unknownBracket',
      });
      expect(decideEntryStopAmend(book(false), book(false), side, edit)).toMatchObject({
        kind: 'refuse',
        reason: 'unknownSize',
      });
    });
  }

  it('an opening beside a lone stranded entry gets the checked cancel alone, its one instruction', () => {
    const book = stranded([limitEntry(LONG, 90, 1, { id: 'u1' })]);
    const u1 = [entryAt('u1', 90)];
    expect(enforceOpeningRisk(book, marketBuy(100, 0.1), 'cap')).toEqual({
      send: false,
      decision: {
        kind: 'refuse',
        reason: 'beyondLastStop',
        reducingSize: 0,
        openingSize: 0.1,
        unknownBracketEntries: u1,
      },
      message: 'Not sent. Cancel the resting entry buy 1 at 90, then retry this order.',
      messageInfo: {
        kind: 'openingRefused',
        params: { closing: 'none', why: { kind: 'checkedAdvice', params: { reason: 'beyondLastStop', entries: u1 } } },
      },
    });
  });

  it('with two stopless entries no single add bounds the trade: cancel advice only', () => {
    const book = stranded([limitEntry(LONG, 90, 1, { id: 'u1' }), limitEntry(LONG, 88, 1, { id: 'u2' })]);
    const warning = readEnforcedRiskBudget(book, LONG)?.warning;
    expect(warning).toEqual(unboundedWarning([entryAt('u1', 90), entryAt('u2', 88)]));
    expect(warning?.message).toBe(
      'The trade is still unbounded. The resting entries buy 1 at 90 and buy 1 at 88 may fill without a stop loss. To protect the trade, cancel them.',
    );
    for (const [id, price] of [
      ['u1', 90],
      ['u2', 88],
    ] as const) {
      const added = stranded(
        book.orders.filter((o) => o.id.startsWith('u')).map((o) => (o.id === id ? { ...o, stopLoss: price - 0.1 } : o)),
      );
      expect(decideEntryStopAmend(book, added, LONG, { orderId: id, toStop: price - 0.1 }).kind).toBe('refuse');
    }
  });

  it('a market send in flight is waited on, never named to cancel', () => {
    const book = enforcedRiskBook({
      plannedStops: { long: 59_000 },
      extraEntries: [{ side: OrderSide.Buy, price: 60_000, nativeSize: 0.01, stop: null, marketFilled: true }],
    });
    const pending = { side: OrderSide.Buy, price: 60_000, nativeSize: 0.01, pending: true };
    expect(readEnforcedRiskBudget(book, LONG)?.warning).toEqual({
      message:
        'The trade is still unbounded. The market order buy 0.01 at 60000 is still pending and may fill without a stop loss; wait for its outcome.',
      messageInfo: { kind: 'unboundedTrade', params: { entries: [pending] } },
      entries: [pending],
    });
  });

  it('carries no warning on a bounded book: budget, stop edits or openings', () => {
    for (const book of [
      workedExamples.linearAddMore(),
      // the same heard fill, once a venue stop covers it
      enforcedRiskBook({
        plannedStops: { long: 59_000 },
        orders: [stopOrder(LONG, 59_800, 0, { id: 'stop' })],
        extraEntries: [heardFill],
      }),
    ]) {
      const budget = readEnforcedRiskBudget(book, LONG);
      expect(budget?.committedLoss).toBeLessThan(Infinity);
      expect(budget).not.toHaveProperty('warning');
      const stop = book.orders.find((order) => order.id === 'stop') as Order;
      const move = (toPrice: number) => ({
        orderId: 'stop',
        fromPrice: stop.price,
        toPrice,
        fromNativeSize: 'whole' as const,
        toNativeSize: 'whole' as const,
        reduceOnly: true,
      });
      for (const mode of ['refuse', 'snap'] as const) {
        expect(decideStopEdit(book, LONG, move(stop.price + 50), mode)).toEqual({ kind: 'allow' });
        expect(decideStopEdit(book, LONG, move(40_000), mode)).not.toHaveProperty('warning');
      }
      const outcome = enforceOpeningRisk(book, marketBuy(60_000, 10), 'refuse');
      expect(outcome.send).toBe(false);
      expect(outcome.decision).not.toHaveProperty('warning');
      expect(outcome.send === false && outcome.message).not.toContain('unbounded');
    }
  });
});

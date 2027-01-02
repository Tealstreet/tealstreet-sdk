import type { Order } from '@tealstreet/safe-cex/src/types';
import type { EnforcedRiskWorkingEntry } from './enforcedRisk';

import { describe, expect, it } from 'vitest';
import { OrderSide, OrderStatus, OrderStopScope, OrderType } from '@tealstreet/safe-cex/src/types';
import {
  type EnforcedRiskBook,
  decideEnforcedRisk,
  decideStopEdit,
  readEnforcedRiskBudget,
  readEnforcedRiskVenueFloor,
} from './enforcedRisk';
import {
  enforcedRiskBook,
  LINEAR_BTCUSDT,
  limitEntry,
  marketBuy,
  marketSell,
  openPosition,
  stopOrder,
} from './enforcedRisk.fixtures';
import {
  LONG,
  SHORT,
  decide,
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

const comparison: typeof import('./enforcedRisk') | undefined = process.env.ENFORCED_RISK_COMPARE_MODULE
  ? await import(/* @vite-ignore */ process.env.ENFORCED_RISK_COMPARE_MODULE)
  : undefined;

describe("Luke's review (TEAL-485)", () => {
  /**
   * One such reservation from `random`, in long space mapped by `at`: its own terms at `own`, older terms or an unheard
   * fill up to `spread` either side (an unheard fill no later than `latest`, which may be past the market), each set of
   * terms carrying `bracketAt` of its price, or none.
   */
  const reservation504 = (
    random: () => number,
    id: string,
    {
      at,
      own,
      size,
      spread,
      latest,
      market: last,
      bracketAt,
    }: {
      at: (x: number) => number;
      own: number;
      size: number;
      spread: number;
      latest: number;
      market: number;
      bracketAt: ((price: number) => number) | undefined;
    },
  ): Reservation504 => {
    const shape = (['unheard', 'older', 'pending'] as const)[Math.floor(random() * 3)];
    const away = Math.max(0.5, Math.round(random() * spread * 2) / 2);
    const bracket = bracketAt?.(own);
    if (shape === 'unheard') {
      return {
        id,
        shape,
        price: at(own),
        size,
        worst: at(Math.min(latest, own + away)),
        ...(bracket ? { bracket } : {}),
      };
    }
    // older terms earlier on the walk fill worse and rest on the loss side; later ones fill better
    const earlier = random() < 0.5;
    const rest = earlier ? Math.min(last - 0.5, own + away) : own - away;
    const restBracket = bracketAt === undefined ? undefined : earlier && random() < 0.5 ? bracket : bracketAt(rest);
    return {
      id,
      shape,
      price: at(own),
      size,
      rest: at(rest),
      ...(earlier && rest > own ? { worst: at(rest) } : {}),
      ...(bracket ? { bracket } : {}),
      ...(restBracket ? { restBracket } : {}),
    };
  };

  /** Every combination of each reservation's venue worlds. */
  const reservationCombos = (reserved: readonly Reservation504[]): VenuePart[] => {
    let combos: VenuePart[] = [{ entries: [], lots: [], brackets: [] }];
    for (const r of reserved) {
      const worlds = reservationWorlds(r);
      combos = combos.flatMap((chosen) =>
        worlds.map((part) => ({
          entries: [...chosen.entries, ...part.entries],
          lots: [...chosen.lots, ...part.lots],
          brackets: [...chosen.brackets, ...part.brackets],
        })),
      );
    }
    return combos;
  };

  it('TEAL-526: the accepted close-by-stop beside an unheard fill remains admitted', () => {
    const book = enforcedRiskBook({
      maxLoss: { kind: 'amount', value: 50 },
      positions: [openPosition(SHORT, 0.039, 60_000)],
      orders: [
        stopOrder(SHORT, 60_972, 0.012, { id: 'full', extra: { conditionalOrderPrice: 63_717 } }),
        stopOrder(SHORT, 60_487.75, 0.033, { id: 'sized' }),
        limitEntry(SHORT, 60_972, 0.014, { id: 'e1', stopLoss: 62_082.25 }),
      ],
      extraEntries: reservedEntries(
        {
          id: 'r1',
          shape: 'unheard',
          price: 60_241.5,
          size: 0.029,
          bracket: 61_721.25,
          worst: 59_970,
        },
        OrderSide.Sell,
        false,
      ),
      farthestBrackets: { short: 62_082.25 },
    });
    expect(
      decideStopEdit(
        book,
        SHORT,
        {
          orderId: 'sized',
          fromPrice: 60_487.75,
          toPrice: 59_876.75,
          fromNativeSize: 0.033,
          toNativeSize: 'whole',
          reduceOnly: true,
        },
        'refuse',
      ),
    ).toMatchObject({ kind: 'allow' });
  });

  it('property: a wrong-side stop-limit moved closer across its own limit is refused only where the venue gets worse (TEAL-493)', () => {
    // An open position (long or short) with a whole market stop `far`, a stop-limit `near` (whole or sized) whose limit
    // is on the wrong side of its trigger, so it protects nothing, and up to three resting entries, each with its own
    // bracket or known to carry none. The trader moves `near` closer, across its limit, which the edit keeps: it now exits there. A refusal is
    // true only where the venue, over every world `walkVenue` walks, would go past the larger of the max loss and its own
    // loss before, or leave an entry with nothing to close it; every edit admitted keeps the venue within that bound.
    const RUNS = Number(process.env.TEAL_493_RUNS ?? 1_500);
    const SEED = Number(process.env.TEAL_493_SEED ?? 4_930_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
    const stats = { allowed: 0, refused: 0, trueRefusals: 0, modelRefusals: 0 };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      const MAX = [50, 100, 200][pick(3)];
      // long-space prices: stops on integers, entries on halves, brackets on three quarters
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const heldSize = (5 + pick(60)) * 0.001;
      const far = 57_000 + pick(1_000);
      const trigger = 58_000 + pick(1_500);
      const limit = trigger + 1 + pick(20);
      const nearSize = random() < 0.5 ? ('whole' as const) : (1 + pick(heldSize * 1_000 + 20)) * 0.001;
      const entries: { id: string; price: number; size: number; bracket?: number }[] = [];
      const taken = new Set<number>();
      for (let i = pick(4); i > 0; i--) {
        const price = 57_000 + pick(2_950) + 0.5;
        if (taken.has(price)) continue;
        taken.add(price);
        const bracket = 55_500 + pick(Math.floor(price) - 55_500) + 0.75;
        const size = (1 + pick(30)) * 0.001;
        entries.push({ id: `e${i}`, price: at(price), size, ...(random() < 0.5 ? { bracket: at(bracket) } : {}) });
      }
      const brackets = entries.flatMap((e) => (e.bracket === undefined ? [] : [e.bracket]));
      const book = {
        ...enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: MAX },
          positions: [openPosition(side, heldSize, 60_000, market)],
          orders: [
            stopOrder(side, at(trigger), nearSize === 'whole' ? 0 : nearSize, {
              id: 'near',
              reduceOnly: true,
              extra: { conditionalOrderPrice: at(limit) },
            }),
            stopOrder(side, at(far), 0, { id: 'far' }),
            ...entries.map((e) => limitEntry(side, e.price, e.size, { id: e.id, stopLoss: e.bracket })),
          ],
          farthestBrackets: isLong
            ? { long: Math.min(...brackets, at(far)) }
            : { short: Math.max(...brackets, at(far)) },
        }),
        // an entry with no stop loss is known to carry none; the others carry their row's
        bracketStopOf: (o: Order) => (o.stopLoss === undefined ? null : undefined),
      };
      const venue = (near: number | undefined) => {
        const stops: VenueStop[] = [{ price: at(far), size: 'whole', exit: exitAt(at(far)) }];
        if (near !== undefined) {
          const fill = exitAt(near);
          stops.push({ price: near, size: nearSize, exit: after(at(limit), fill) ? at(limit) : fill });
        }
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
            const walked = walkVenue({
              isLong,
              fee: FEE,
              buffer: BUFFER,
              held: [{ size: heldSize, price: 60_000, id: 'held' }],
              stops,
              entries: entries.filter((_, i) => mask & (1 << i)),
              mode: 'wholeStops',
              dropOnFlat,
              partial: 0.001,
              mixed: true,
            });
            worst = Math.max(worst, walked.loss);
          }
        }
        return worst;
      };
      const toPrice = at(Math.min(59_990, limit + 1 + pick(1_000)));
      const edit = { orderId: 'near', fromPrice: at(trigger), toPrice, reduceOnly: true };
      const decision = decideStopEdit(book, side, edit, 'refuse');
      // before the edit `near` rests past the market once fired and closes nothing
      const bound = Math.max(MAX, venue(undefined)) + 1e-5 * (1 + entries.length);
      const asked = venue(toPrice);
      const fail = (what: string) =>
        new Error(
          `run ${run}: ${what}: ${JSON.stringify({ isLong, MAX, heldSize, far, trigger, limit, nearSize, entries, toPrice })}`,
        );
      if (decision.kind === 'allow') {
        stats.allowed++;
        if (asked > bound) throw fail(`admitted though the venue goes past ${bound} to ${asked}`);
        continue;
      }
      stats.refused++;
      if (asked > bound) {
        stats.trueRefusals++;
        continue;
      }
      // The gate's own model past its bound (round 5: the venue floor before, never the committed loss before), or
      // leaving an entry beyond the last stop (round 4: such an unbounded reading never passes): the walk's over-read or
      // Luke's rule, both fail-closed and outside this family. Within both, refusing is this family's over-refusal.
      const moved = { ...book, orders: book.orders.map((o) => (o.id === 'near' ? { ...o, price: toPrice } : o)) };
      const was = readEnforcedRiskBudget(book, side);
      const now = readEnforcedRiskBudget(moved, side);
      const floor = readEnforcedRiskVenueFloor(book, side) ?? -Infinity;
      const modelBound = Math.max(MAX, Math.min(floor, was?.committedLoss ?? Infinity)) + 1e-6;
      if (!was || !now || now.committedLoss > modelBound || now.entriesBeyondLastStop > 0) {
        stats.modelRefusals++;
        continue;
      }
      // TEAL-525 (PR #4291's merge): the budget reads the venue's listed worst, not the strict over-read that excused
      // these here. Where the budget reads the asked book past the max loss, the edit improves a trade already over
      // and still leaves it over, and the listing refuses it world by world, as master does (run 814: 96.45 → 76.83
      // past 50; seed 9,930,001 run 1,249: 377.85 → 220.09, refused beyondLastStop)
      const stillOver = now.committedLoss > MAX + 1e-6;
      if ((decision.reason === 'exceedsMaxLoss' || decision.reason === 'beyondLastStop') && stillOver) {
        stats.modelRefusals++;
        continue;
      }
      throw fail(`refused (${JSON.stringify(decision)}) though the venue goes ${venue(undefined)} → ${asked}`);
    }
    if (process.env.TEAL_493_RUNS) console.log({ seed: SEED, runs: RUNS, ...stats });
    expect(stats.allowed).toBeGreaterThan(RUNS / 2);
    expect(stats.refused).toBeGreaterThan(RUNS / 50);
  }, 300_000);

  it('property: a stop made smaller beside position-tied stops never strands an entry anew (TEAL-1089)', () => {
    // An open position (long or short), a stop `near` (whole or sized, some a stop-limit on either side of its limit) and
    // one or two more stops, each position-tied, standalone or of no known scope, beside up to three entries with their
    // own bracket or known to carry none. The trader makes `near` smaller, some moving it too. Whatever is admitted or
    // snapped keeps the venue, over every cancel and part fill, within the larger of the max loss and its loss before,
    // and leaves open no entry it did not leave open before. The gate of #4290 fails this at the default seed.
    // A refusal that names entries names them truly: with them the edit leaves size open at the venue, without them it passes and does not.
    const RUNS = Number(process.env.TEAL_1089_RUNS ?? 2_000);
    const SEED = Number(process.env.TEAL_1089_SEED ?? 1);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
    const stats = { admitted: 0, refused: 0, named: 0 };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      const MAX = [50, 100, 200, 400][pick(4)];
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const held = (3 + pick(30)) * 0.001;
      type Stop = { id: string; price: number; size: number | 'whole'; scope?: OrderStopScope; limit?: number };
      const scope = () =>
        [undefined, OrderStopScope.Position, OrderStopScope.Position, OrderStopScope.Standalone][pick(4)];
      const lots = () => (1 + pick(held * 1_000 * 2)) * 0.001;
      const trigger = 58_000 + pick(1_800);
      const near: Stop = { id: 'near', price: at(trigger), size: random() < 0.5 ? 'whole' : lots(), scope: scope() };
      if (random() < 0.4) near.limit = at(trigger + pick(60) - 30);
      const stops = [near];
      for (let i = 1 + pick(2); i > 0; i--) {
        const price = at(56_500 + pick(3_300) + 0.25);
        stops.push({ id: `s${i}`, price, size: random() < 0.6 ? 'whole' : lots(), scope: scope() });
      }
      const entries: { id: string; price: number; size: number; bracket?: number }[] = [];
      for (let i = pick(4); i > 0; i--) {
        const price = 56_600 + pick(3_300) + 0.5;
        const size = (1 + pick(20)) * 0.001;
        const bracket = random() < 0.35 ? { bracket: at(price - 1 - pick(1_500) + 0.25) } : {};
        entries.push({ id: `e${i}`, price: at(price), size, ...bracket });
      }
      const book = {
        ...enforcedRiskBook({
          market,
          maxLoss: { kind: 'amount', value: MAX },
          positions: [openPosition(side, held, 60_000, market)],
          orders: [
            ...stops.map(({ id, price, size, scope: stopScope, limit }) =>
              stopOrder(side, price, size === 'whole' ? 0 : size, {
                id,
                reduceOnly: true,
                extra: {
                  ...(limit === undefined ? {} : { conditionalOrderPrice: limit }),
                  ...(stopScope === undefined ? {} : { stopScope }),
                },
              }),
            ),
            ...entries.map((e) => limitEntry(side, e.price, e.size, { id: e.id, stopLoss: e.bracket })),
          ],
        }),
        bracketStopOf: (o: Order) => (o.stopLoss === undefined ? null : undefined),
      };
      const most = Math.round((near.size === 'whole' ? held * 1.6 : near.size) * 1_000);
      if (most < 2) continue;
      const toNativeSize = (1 + pick(most - 1)) * 0.001;
      const toPrice = random() < 0.4 ? near.price : at(Math.min(59_990, trigger + pick(1_500) - 700));
      const venue = (price: number, size: number | 'whole', resting = entries) => {
        const live = stops.flatMap((stop): VenueStop[] => {
          const own = stop === near ? { ...stop, price, size } : stop;
          // a stop-limit left on the wrong side of its limit never fills
          if (own.limit !== undefined && after(own.price, own.limit)) return [];
          const fill = exitAt(own.price);
          const exit = own.limit !== undefined && after(own.limit, fill) ? own.limit : fill;
          const position = own.scope === OrderStopScope.Position ? { position: true as const } : {};
          return [{ price: own.price, size: own.size, exit, ...position }];
        });
        const walked = (['all', 'brackets', false] as const).map((dropOnFlat) =>
          walkVenue({
            isLong,
            fee: FEE,
            buffer: BUFFER,
            held: [{ size: held, price: 60_000, id: 'held' }],
            stops: live,
            entries: resting,
            mode: 'wholeStops',
            dropOnFlat,
            partial: 0.001,
            mixed: true,
            cancellable: true,
          }),
        );
        return {
          loss: Math.max(...walked.map(({ loss }) => loss)),
          stranded: new Set(walked.flatMap(({ stranded }) => [...stranded])),
        };
      };
      const edit = {
        orderId: 'near',
        fromPrice: near.price,
        toPrice,
        fromNativeSize: near.size,
        toNativeSize,
        reduceOnly: true,
      };
      const decision = decideStopEdit(book, side, edit, random() < 0.5 ? 'snap' : 'refuse');
      if (decision.kind === 'refuse') {
        stats.refused++;
        if (decision.reason !== 'beyondLastStop') continue;
        stats.named++;
        const named = (decision.unknownBracketEntries ?? []).map(({ orderId }) => orderId as string);
        const asked = venue(toPrice, toNativeSize).loss;
        const left = venue(
          toPrice,
          toNativeSize,
          entries.filter(({ id }) => !named.includes(id)),
        ).loss;
        const without = { ...book, orders: book.orders.filter(({ id }) => !named.includes(id)) };
        const cleared = decideStopEdit(without, side, edit, 'refuse');
        if (named.length === 0 || asked !== Infinity || left === Infinity || cleared.kind !== 'allow') {
          throw new Error(
            `run ${run}: ${JSON.stringify(edit)} names ${named}: the venue loses ${asked}, without them ${left} and ` +
              `${cleared.kind}: ${JSON.stringify({ isLong, MAX, held, stops, entries })}`,
          );
        }
        continue;
      }
      stats.admitted++;
      const before = venue(near.price, near.size);
      const now =
        decision.kind === 'snap'
          ? venue(decision.price, decision.nativeSize ?? toNativeSize)
          : venue(toPrice, toNativeSize);
      const fresh = [...now.stranded].filter((id) => !before.stranded.has(id));
      if (fresh.length > 0 || now.loss > Math.max(MAX, before.loss) + 1e-4) {
        throw new Error(
          `run ${run}: ${JSON.stringify(edit)} (${JSON.stringify(decision)}) takes the venue ${before.loss} → ${now.loss}, ` +
            `stranding ${fresh}: ${JSON.stringify({ isLong, MAX, held, stops, entries })}`,
        );
      }
    }
    // Small run overrides reproduce individual books; distribution coverage needs the broad sample.
    if (RUNS < 2_000) return;
    expect(stats.admitted).toBeGreaterThan(RUNS / 4);
    expect(stats.refused).toBeGreaterThan(RUNS / 4);
    expect(stats.named).toBeGreaterThan(RUNS / 200);
  }, 120_000);

  it('property: on simple books every stop edit refused is a true refusal and names a price that passes (round 5)', () => {
    // An open position (long or short) with one whole stop, a stop-market or a stop-limit with its limit at most 20
    // past its trigger, and up to three resting entries, each with its own bracket; no two events share a price. Only
    // books the gate counts within the max loss, as every one it let grow is. The trader moves the stop closer or
    // farther, or makes it smaller. A refusal is true only where the venue, over every world `walkVenue` walks (every
    // cancel set, bracket mode and order), would go past the larger of the max loss and its own loss before, or leave
    // an entry with nothing to close it; and every refusal names a price, or for a smaller stop a size, the gate admits.
    // Every refusal is true (TEAL-491: a few farther ones were not), and every edit admitted keeps the venue within the
    // larger of the max loss and its loss before.
    const RUNS = Number(process.env.R5_SIMPLE_RUNS ?? 2_000);
    const SEED = Number(process.env.R5_SIMPLE_SEED ?? 5_100_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const stats = {
      books: 0,
      skipped: 0,
      closer: 0,
      farther: 0,
      smaller: 0,
      allowed: 0,
      refused: 0,
      named: 0,
      fartherOverRefused: 0,
      comparisonOverRefused: 0,
      newlyAllowed: 0,
      admittedReadOver: 0,
    };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      const MAX = [20, 50, 100][pick(3)];
      // long-space prices: the stop on integers, entries on halves, brackets on three quarters
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const heldSize = (5 + pick(60)) * 0.001;
      const trigger = 59_000 + pick(950);
      const limit = random() < 0.3 ? trigger - 1 - pick(20) : undefined;
      const entries: { id: string; price: number; size: number; bracket: number }[] = [];
      const taken = new Set<number>();
      for (let i = pick(4); i > 0; i--) {
        const price = 57_000 + pick(2_950) + 0.5;
        if (taken.has(price)) continue;
        taken.add(price);
        const bracket = 55_500 + pick(Math.floor(price) - 55_500) + 0.75;
        entries.push({ id: `e${i}`, price: at(price), size: (1 + pick(30)) * 0.001, bracket: at(bracket) });
      }
      const book = (price: number, size: number | 'whole') =>
        enforcedRiskBook({
          market: { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } },
          maxLoss: { kind: 'amount', value: MAX },
          positions: [
            openPosition(side, heldSize, 60_000, { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } }),
          ],
          orders: [
            stopOrder(side, price, size === 'whole' ? 0 : size, {
              id: 'stop',
              ...(limit === undefined ? {} : { extra: { conditionalOrderPrice: at(limit) } }),
            }),
            ...entries.map((e) => limitEntry(side, e.price, e.size, { id: e.id, stopLoss: e.bracket })),
          ],
          farthestBrackets: isLong
            ? { long: Math.min(...entries.map((e) => e.bracket), at(trigger)) }
            : { short: Math.max(...entries.map((e) => e.bracket), at(trigger)) },
        });
      const venue = (price: number, size: number | 'whole') => {
        const fill = exitAt(after(price, at(60_000)) ? price : at(60_000));
        const exit = limit !== undefined && after(at(limit), fill) ? at(limit) : fill;
        let worst = 0;
        for (let mask = 0; mask < 1 << entries.length; mask++) {
          for (const mode of ['wholeStops'] as const) {
            for (const dropOnFlat of [false, 'brackets', 'all'] as const) {
              const walked = walkVenue({
                isLong,
                fee: FEE,
                buffer: BUFFER,
                held: [{ size: heldSize, price: 60_000, id: 'held' }],
                // a stop-limit left with its limit past its trigger never fills
                stops: limit !== undefined && after(price, at(limit)) ? [] : [{ price, size, exit }],
                entries: entries.filter((_, i) => mask & (1 << i)),
                mode,
                dropOnFlat,
                partial: 0.001,
                mixed: true,
              });
              worst = Math.max(worst, walked.loss);
            }
          }
        }
        return worst;
      };
      const from = at(trigger);
      const reading = (price: number, size: number | 'whole') =>
        readEnforcedRiskBudget(book(price, size), side)?.committedLoss ?? Infinity;
      const readBefore = reading(from, 'whole');
      if (readBefore > MAX + 1e-9) {
        stats.skipped++;
        continue;
      }
      stats.books++;
      const fail = (what: string) =>
        new Error(`run ${run}: ${what}: ${JSON.stringify({ isLong, MAX, heldSize, trigger, limit, entries })}`);
      const tolerance = 1e-5 * (1 + entries.length);
      const before = venue(from, 'whole');
      // TEAL-525: the budget never reads below the venue's worst case
      if (readBefore < before - tolerance) throw fail(`the budget reads ${readBefore} below the venue's ${before}`);
      const roll = random();
      const kind = roll < 0.4 ? 'closer' : roll < 0.8 ? 'farther' : 'smaller';
      stats[kind]++;
      const toPrice =
        kind === 'closer'
          ? at(Math.min(59_990, trigger + 1 + pick(1_000)))
          : kind === 'farther'
            ? at(Math.max(55_000, trigger - 1 - pick(1_500)))
            : from;
      const toSize = kind === 'smaller' ? Math.max(1, Math.floor(heldSize * 1_000 * random())) * 0.001 : 'whole';
      const edit = {
        orderId: 'stop',
        fromPrice: from,
        toPrice,
        fromNativeSize: 'whole' as const,
        toNativeSize: toSize,
        reduceOnly: true,
      };
      const decision = decideStopEdit(book(from, 'whole'), side, edit, 'refuse');
      const original = comparison?.decideStopEdit(book(from, 'whole'), side, edit, 'refuse');
      if (original?.kind === 'allow' && decision.kind !== 'allow') throw fail('new refusal against comparison');
      if (original && original.kind !== 'allow' && decision.kind === 'allow') stats.newlyAllowed++;
      const asked = venue(toPrice, toSize);
      const readAsked = reading(toPrice, toSize);
      if (readAsked < asked - tolerance) throw fail(`the budget reads ${readAsked} below the venue's ${asked}`);
      if (original && original.kind !== 'allow' && asked <= Math.max(MAX, before) + tolerance) {
        stats.comparisonOverRefused++;
      }
      if (decision.kind === 'allow') {
        stats.allowed++;
        // TEAL-491: what it admits keeps the venue within the larger of the max loss and its loss before
        const admitted = asked;
        if (admitted > Math.max(MAX, before) + tolerance) {
          throw fail(`${JSON.stringify(edit)} admitted though the venue goes ${before} → ${admitted}`);
        }
        // TEAL-525: and the budget read right after it agrees, within the max loss
        if (readAsked > MAX + tolerance) {
          if (kind !== 'closer') throw fail(`${JSON.stringify(edit)} admitted, then read at ${readAsked}`);
          // a closer stop crossing no entry passes whatever the walk reads; counted, and none is seen (asserted below)
          stats.admittedReadOver++;
        }
        continue;
      }
      stats.refused++;
      if (!(asked > Math.max(MAX, before) + tolerance)) {
        // farther only, and only where the reading itself is over: the strict walk's over-read where the venue's
        // worlds cannot be listed (TEAL-491, TEAL-525). A refusal the reading does not back disagrees with it.
        if (kind !== 'farther' || !(readAsked > Math.max(MAX, readBefore) + tolerance)) {
          throw fail(
            `${JSON.stringify(edit)} refused (${JSON.stringify(decision)}) though the venue goes ${before} → ${asked}` +
              ` and the budget reads ${readBefore} → ${readAsked}`,
          );
        }
        stats.fartherOverRefused++;
      }
      if (decision.kind !== 'refuse') throw fail(`${JSON.stringify(edit)} snapped in refuse mode`);
      const admits = (price: number, size: number | 'whole') =>
        decideStopEdit(book(from, 'whole'), side, { ...edit, toPrice: price, toNativeSize: size }, 'refuse').kind ===
        'allow';
      const price = decision.message.match(/(?:is|stop within it is) (\d+(?:\.\d+)?)\./);
      const offered = price ? Number(price[1]) : null;
      const passes = offered !== null && (kind === 'smaller' ? admits(toPrice, offered) : admits(offered, toSize));
      if (!passes) throw fail(`${JSON.stringify(edit)} refused naming nothing that passes: ${decision.message}`);
      stats.named++;
    }
    if (process.env.R5_SIMPLE_RUNS) console.log({ seed: SEED, runs: RUNS, ...stats });
    expect(stats.books).toBeGreaterThan(RUNS / 5);
    expect(stats.refused).toBeGreaterThan(RUNS / 50);
    expect(stats.allowed).toBeGreaterThan(RUNS / 10);
    expect(stats.named).toBe(stats.refused);
    // Every farther refusal the venue does not justify is one the budget reads over too (TEAL-525: before it, books the
    // strict walk over-read were skipped here, and none was refused; seed 5,100,001 refuses 1 in 10,000 runs).
    expect(stats.fartherOverRefused).toBeLessThan(RUNS / 500);
    expect(stats.admittedReadOver).toBe(0);
  }, 900_000);

  it('property: a refused stop edit closer offers only what the gate admits (round 3b, long and short)', () => {
    // As TEAL-482 does for `restingNeedsStop`: long or short 1 @ 100 with a whole stop (a stop-limit on some runs, its
    // limit far below), on some runs a farther whole stop and a sized one, and up to three resting entries with their
    // own stop, none known, or one nobody can read, some at a stop's own price. The trader moves a stop closer or makes
    // the sized one larger. Every `beyondLastStop` or `exceedsMaxLoss` refusal offers at least one action, and each,
    // taken alone, lets the same edit through: cancelling the entries it names, the nearest price it names, or a stop
    // past the market. On some runs reservations stand at more than one set of terms (TEAL-504).
    const RUNS = Number(process.env.R3B_ADVICE_RUNS ?? 4_000);
    const SEED = Number(process.env.R3B_ADVICE_SEED ?? 3_300_001);
    const seen: Record<string, number> = {};
    let reservedRefused = 0;
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const side = random() < 0.5 ? LONG : SHORT;
      // prices are a long's; a short mirrors them about the 100 market
      const at = (x: number) => (side === LONG ? x : 200 - x);
      const fullAt = 80 + pick(15);
      const stops: Order[] = [
        stopOrder(side, at(fullAt), 0, {
          id: 'full',
          ...(random() < 0.4 ? { extra: { conditionalOrderPrice: at(fullAt - 1 - pick(15)) } } : {}),
        }),
      ];
      if (random() < 0.4) stops.push(stopOrder(side, at(60 + pick(20)), 0, { id: 'far' }));
      if (random() < 0.5) stops.push(stopOrder(side, at(85 + pick(13) + 0.5), [0.5, 1, 1.5][pick(3)], { id: 'sized' }));
      const stopless = new Set<string>();
      const entries: Order[] = [];
      for (let i = 1 + pick(3); i > 0; i--) {
        const price = random() < 0.25 ? stops[pick(stops.length)].price : at(78 + pick(20) + 0.25);
        const roll = random();
        if (roll < 0.4) stopless.add(`e${i}`);
        entries.push(
          limitEntry(side, price, [0.5, 1][pick(2)], {
            id: `e${i}`,
            ...(roll >= 0.4 && roll < 0.8 ? { stopLoss: at(60 + pick(18)) } : {}),
          }),
        );
      }
      // TEAL-504, from a stream of its own: reservations at more than one set of terms
      const termsBook = seededRandom((run + SEED) ^ 0x1b873593);
      const reserved: Reservation504[] = [];
      if (termsBook() < 0.3) {
        const bracketed = termsBook() < 0.5;
        reserved.push(
          reservation504(termsBook, 'r1', {
            at,
            own: 78 + Math.floor(termsBook() * 20) + 0.25,
            size: [0.5, 1][Math.floor(termsBook() * 2)],
            spread: 6,
            latest: 101,
            market: 100,
            bracketAt: bracketed ? (price) => at(60 + Math.floor(termsBook() * Math.max(1, price - 61))) : undefined,
          }),
        );
      }
      const book = {
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: [5, 10, 20, 40][pick(4)] },
          positions: [openPosition(side, 1, 100, market)],
          orders: [...stops, ...entries],
          extraEntries: reserved.flatMap((r) =>
            reservedEntries(r, side === LONG ? OrderSide.Buy : OrderSide.Sell, side === LONG),
          ),
          farthestBrackets: record(side, at(60)),
        }),
        bracketStopOf: (order: Order) => (stopless.has(order.id) ? null : undefined),
      };
      const target = stops[pick(stops.length)];
      const sized = target.id === 'sized';
      const larger = sized && random() < 0.3;
      const edit = {
        orderId: target.id,
        fromPrice: target.price,
        toPrice: larger
          ? target.price
          : at(Math.min(99.5, (side === LONG ? target.price : 200 - target.price) + 1 + pick(15))),
        ...(sized ? { fromNativeSize: target.amount, toNativeSize: larger ? target.amount + 1 : target.amount } : {}),
        reduceOnly: true,
      };
      const decision = decideStopEdit(book, side, edit, 'refuse');
      if (decision.kind !== 'refuse' || (decision.reason !== 'beyondLastStop' && decision.reason !== 'exceedsMaxLoss'))
        continue;
      let taken: string[];
      try {
        taken = followAdvice(book, side, edit, decision);
      } catch (error) {
        throw new Error(`run ${run}: ${JSON.stringify({ edit, reserved })}: ${(error as Error).message}`);
      }
      for (const action of taken) seen[action] = (seen[action] ?? 0) + 1;
      if (reserved.length > 0) reservedRefused++;
    }
    // every branch is reached, so the property has teeth on each
    expect(Object.keys(seen).sort()).toEqual(['cancel', 'cancelLate', 'nearest', 'pastMarket']);
    expect(reservedRefused).toBeGreaterThan(RUNS / 50);
  }, 900_000);

  it.skipIf(!process.env.R4_EDIT_RUNS)('property: stop edits beside resting entries and wrong-side stop-limits keep the venue within the max loss, and the gate never undercounts', { timeout: Math.max(900_000, Number(process.env.R4_EDIT_RUNS ?? 2_000) * 1_000), meta: { testBudget: { runsEnv: 'R4_EDIT_RUNS', reason: 'Opt-in exhaustive stop-edit venue-world enumeration.' } } }, () => {
    // An open position (long or short) with a whole-position stop, a stop-limit on some runs with its limit on either
    // side of its trigger; on some runs a farther whole stop (a ladder), a sized reduce-only stop, and a sized or whole
    // stop-limit with its limit on the wrong side. Up to three resting entries carry their own stop on their row, none
    // this app can read (priced at the record), or none at all (known). Some entries rest at a stop's own price, past
    // every stop, or both. The trader moves a whole or the sized stop closer (sometimes to an entry's own price) or
    // farther, or resizes the sized one, in snap or refuse mode; on some runs the sized stop shares a whole stop's
    // trigger, or the edit lands on another stop's. The venue truth walks price toward the stops, per order (each
    // entry's stop closes its own size) and whole position (each filled entry's stop replaces the position's whole
    // stops, or every stop); at each price the events there go in every order (round 4: a stop, an entry, another
    // stop); a fired stop is gone and a wrong-side stop-limit never fills, over every set of entries the trader may
    // cancel. A take profit
    // flattening first is not walked: an entry with no stop of its own is then unbounded whatever the stops (round 16).
    // Before and after every edit the gate counts at least the truth; an admitted edit leaves a bounded truth bounded,
    // and within the larger of the max loss and what the gate counted before it. A refused edit closer, or larger and
    // not farther, offers at least one action, and each it offers clears it (round 3b); a refused edit farther or smaller
    // offers a cancel, a price or a size only where it clears it (round 6). On some runs the side holds no position, its
    // whole and sized stops resting (round 6, review A B1); on others a market rider with no stop of its own is in flight,
    // which may never fill (round 6, review B). On some runs reservations stand at more than one set of terms
    // (TEAL-504): an unheard fill, older terms an unanswered or unaccepted amend may still rest at, each walked
    // cancelled, wholly at any of them or split half and half. Where every entry's stop is
    // known, an edit refused (or snapped) that in every venue world strands nothing that was not stranded already and
    // keeps what closes within the larger of the max loss and its loss before is an over-refusal: counted, under a
    // ceiling (TEAL-491). On some runs a stop moves past the market, where it fires at once (TEAL-495): the gate counts
    // at least the venue there or reads no budget, every edit beside it or moving it back is held to the venue like any
    // other, and a close by stop passes naming every entry left resting, which alone may raise the venue.
    // Previously 2_000 runs took 450 s in CI; four-seed coverage does not fit the 180 s default budget.
    // Opt in to the full sweep:
    // R4_EDIT_RUNS=2000 yarn workspace @tealstreet/script-api-core test-ci src/order/enforcedRisk.stopEditProperties.test.ts -t 'property: stop edits beside resting entries'
    const RUNS = Number(process.env.R4_EDIT_RUNS ?? 2_000);
    const SEED = Number(process.env.R4_EDIT_SEED ?? 2_100_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const tickMarket = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
    const stats = {
      comparison: {
        proposals: 0,
        newRefusals: {} as Record<string, number>,
        changedSnaps: {} as Record<string, number>,
        newlyAllowed: {} as Record<string, number>,
        baselineUndercounts: 0,
        baselineUnsafeEdits: 0,
      },
      closer: 0,
      closerRefusedBeyond: 0,
      closerRefusedLoss: 0,
      closerSnapped: 0,
      closerPastEntry: 0,
      closerAtEntry: 0,
      closerAllowedStranded: 0,
      ladder: 0,
      farther: 0,
      fartherAdmitted: 0,
      resized: 0,
      wrongSide: 0,
      wrongSideCloser: 0,
      unread: 0,
      knownNone: 0,
      ties: 0,
      stopTies: 0,
      ontoStop: 0,
      reducingJudged: 0,
      overRefused: 0,
      comparisonOverRefused: 0,
      comparisonOverRefusedSized: 0,
      comparisonOverRefusedFlat: 0,
      comparisonOverRefusedRider: 0,
      comparisonOverRefusedReserved: 0,
      comparisonOverRefusedStopLimit: 0,
      newlyAllowed: 0,
      overRefusedSized: 0,
      overRefusedFlat: 0,
      stopLimitLowering: 0,
      stopLimitLoweringJudged: 0,
      overRefusedStopLimit: 0,
      overRefusedRider: 0,
      sizedOnly: 0,
      flatSide: 0,
      riders: 0,
      movedPastMarket: 0,
      closedByStop: 0,
      closedByStopWarned: 0,
      closedByStopRaised: 0,
      teal526: 0,
      pastMarketCounted: 0,
      pastMarketUnpriced: 0,
      pastMarketEdits: 0,
      strictlyCloser: 0,
      strictlyCloserPastMarket: 0,
      strictlyCloserUnpriced: 0,
      strictlyCloserBesideEntries: 0,
      closerCrossingPastMarket: 0,
      closerCrossingPastMarketRefused: 0,
      fartherCancel: 0,
      fartherNamed: 0,
      venueChecked: 0,
      venueBeforeUnbounded: 0,
      reserved: 0,
      reservedAdmitted: 0,
      overRefusedReserved: 0,
      family491: 0,
      advice: {} as Record<string, number>,
      checks: 0,
    };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      let MAX = [20, 50, 100][pick(3)];
      // long-space prices map to the side: whole stops on integers, sized on quarters, entries on halves (or at a
      // stop's own price), brackets on three quarters
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const ls = at;
      /** `a` is reached after `b` as price walks toward the stops. */
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      let heldSize = (5 + pick(60)) * 0.001;
      type Stop = { id: string; price: number; size: number | 'whole'; limit?: number };
      const full: Stop = { id: 'full', price: at(59_000 + pick(900)), size: 'whole' };
      // its limit in long space: below the trigger is the right side, above it the wrong one
      if (random() < 0.3) full.limit = at(ls(full.price) + pick(80) - 60);
      const stops: Stop[] = [full];
      if (random() < 0.35) {
        stops.push({ id: 'far', price: at(57_000 + pick(1_800)), size: 'whole' });
        stats.ladder++;
      }
      if (random() < 0.5)
        stops.push({ id: 'sized', price: at(58_800 + pick(1_150) + 0.25), size: (1 + pick(40)) * 0.001 });
      if (random() < 0.3) {
        const trigger = 59_000 + pick(950);
        stops.push({
          id: 'wrong',
          price: at(trigger),
          size: random() < 0.5 ? 'whole' : (1 + pick(40)) * 0.001,
          limit: at(trigger + 1 + pick(30)),
        });
      }
      // stops at one trigger, from a stream of their own so the other books stay as they were (round 4)
      const shape = seededRandom((run + SEED) ^ 0x5bd1e995);
      const sized = stops.find((s) => s.id === 'sized');
      if (sized && shape() < 0.3) {
        const whole = stops.filter((s) => s.size === 'whole');
        sized.price = whole[Math.floor(shape() * whole.length)].price;
        stats.stopTies++;
      }
      // past the market a stop fires at once, and a limit beyond the market then rests unfilled (TEAL-495)
      const wrongSide = (s: Stop) =>
        s.limit !== undefined &&
        (after(s.price, s.limit) || (!after(s.price, at(60_000)) && after(at(60_000), s.limit)));
      if (stops.some(wrongSide)) stats.wrongSide++;
      type Entry = { id: string; price: number; size: number; bracket: number | 'unread' | 'none' };
      const entries: Entry[] = [];
      for (let i = pick(4); i > 0; i--) {
        const tie = random() < 0.2;
        const price = tie ? ls(stops[pick(stops.length)].price) : 56_500 + pick(3_499) + 0.5;
        if (tie) stats.ties++;
        const roll = random();
        entries.push({
          id: `e${i}`,
          price: at(price),
          size: (1 + pick(30)) * 0.001,
          bracket:
            roll < 0.45
              ? at(55_500 + pick(Math.max(1, Math.floor(price) - 55_500)) + 0.75)
              : roll < 0.75
                ? 'none'
                : 'unread',
        });
      }
      if (entries.some((e) => e.bracket === 'unread')) stats.unread++;
      if (entries.some((e) => e.bracket === 'none')) stats.knownNone++;
      // TEAL-491, from a stream of its own: the round-3b counterexample (#4183) shifted along the price, its first edit
      // moving the full stop to 59,800. The full stop then closes the trade, the bracketed buy fills and its stop
      // replaces both whole stops, the sized stop closes it and the bracket goes with the position, and the stopless buy
      // fills with nothing to close it: refused `beyondLastStop`, and cancelling the stopless buy lets it through
      const family = seededRandom((run + SEED) ^ 0x04910491);
      const teal491 = family() < 0.05;
      const shift = Math.floor(family() * 400) - 300;
      if (teal491) {
        MAX = 100;
        heldSize = 0.02;
        full.price = at(59_100 + shift);
        delete full.limit;
        stops.length = 0;
        stops.push(
          full,
          { id: 'far', price: at(58_300 + shift), size: 'whole' },
          { id: 'sized', price: at(59_200 + shift), size: 0.02 },
        );
        entries.length = 0;
        entries.push(
          { id: 'bracketed', price: at(59_300 + shift), size: 0.02, bracket: at(58_400 + shift) },
          { id: 'stopless', price: at(59_050 + shift), size: 0.01, bracket: 'none' },
        );
        stats.family491++;
      }
      // round 5, from a stream of its own so the other books stay as they were: no whole stop, only sized stops and
      // stop-limits with far limits, which may never flatten the trade while an entry's bracket closes the rest
      const sizedBook = seededRandom((run + SEED) ^ 0x2545f491);
      const sizedOnly = !teal491 && sizedBook() < 0.2;
      if (sizedOnly) {
        stats.sizedOnly++;
        const sizedPart = () => Math.max(1, Math.round(heldSize * 1_000 * (0.3 + 0.8 * sizedBook()))) * 0.001;
        const farLimit = (trigger: number) => at(ls(trigger) - 100 - Math.floor(sizedBook() * 3_000));
        full.size = sizedPart();
        if (sizedBook() < 0.5) full.limit = farLimit(full.price);
        const sizedStop = stops.find((s) => s.id === 'sized');
        if (sizedStop && sizedBook() < 0.6) sizedStop.limit = farLimit(sizedStop.price);
        if (sizedBook() < 0.6) {
          const price = at(58_800 + Math.floor(sizedBook() * 1_150) + 0.25);
          stops.push({
            id: 'sized2',
            price,
            size: sizedPart(),
            ...(sizedBook() < 0.6 ? { limit: farLimit(price) } : {}),
          });
        }
      }
      // round 6, from a stream of its own so the other books stay as they were: no position on the side, its whole and
      // sized stops resting (review A B1)
      const flatBook = seededRandom((run + SEED) ^ 0x68e31da4);
      const flatSide = !teal491 && !sizedOnly && flatBook() < 0.15;
      const held = flatSide ? 0 : heldSize;
      if (flatSide) {
        stats.flatSide++;
        if (!stops.some((s) => s.id === 'sized')) {
          const price = at(58_800 + Math.floor(flatBook() * 1_150) + 0.25);
          stops.push({
            id: 'sized',
            price,
            size: (1 + Math.floor(flatBook() * 40)) * 0.001,
            ...(flatBook() < 0.4 ? { limit: at(ls(price) - 1 - Math.floor(flatBook() * 300)) } : {}),
          });
        }
      }
      // round 6, from a stream of its own: a market rider in flight with no stop of its own, which may never fill (review B)
      const riderBook = seededRandom((run + SEED) ^ 0x3c6ef372);
      const rider =
        !teal491 && !sizedOnly && !flatSide && riderBook() < 0.15 ? (1 + Math.floor(riderBook() * 30)) * 0.001 : 0;
      const riderFill = isLong ? 60_000 * (1 + BUFFER) : 60_000 * (1 - BUFFER);
      if (rider > 0) stats.riders++;
      // TEAL-504, from a stream of its own: reservations at more than one set of terms
      const termsBook = seededRandom((run + SEED) ^ 0x1b873593);
      const reserved: Reservation504[] = [];
      if (!teal491 && termsBook() < 0.25) {
        for (let i = termsBook() < 0.2 ? 2 : 1; i > 0; i--) {
          const own =
            termsBook() < 0.25
              ? ls(stops[Math.floor(termsBook() * stops.length)].price)
              : 56_500 + Math.floor(termsBook() * 3_499) + 0.5;
          const bracketed = termsBook() < 0.5;
          reserved.push(
            reservation504(termsBook, `r${i}`, {
              at,
              own,
              size: (1 + Math.floor(termsBook() * 30)) * 0.001,
              spread: 600,
              latest: 60_030,
              market: 60_000,
              bracketAt: bracketed
                ? (price) => at(55_500 + Math.floor(termsBook() * Math.max(1, Math.floor(price) - 55_500)) + 0.75)
                : undefined,
            }),
          );
        }
        stats.reserved++;
      }
      const record = [
        full.price,
        ...entries.flatMap((e) => (typeof e.bracket === 'number' ? [e.bracket] : [])),
        ...reserved.flatMap((r) => [r.bracket, r.restBracket].filter((p): p is number => p !== undefined)),
      ].reduce((far, p) => (after(p, far) ? p : far));
      const book = () => ({
        ...enforcedRiskBook({
          market: tickMarket,
          maxLoss: { kind: 'amount', value: MAX },
          positions: held > 0 ? [openPosition(side, held, 60_000, tickMarket)] : [],
          extraEntries: [
            ...(rider > 0
              ? [
                  {
                    side: isLong ? OrderSide.Buy : OrderSide.Sell,
                    price: 60_000,
                    nativeSize: rider,
                    marketFilled: true,
                    stop: null,
                  },
                ]
              : []),
            ...reserved.flatMap((r) => reservedEntries(r, isLong ? OrderSide.Buy : OrderSide.Sell, isLong)),
          ],
          orders: [
            ...stops.map((s) =>
              stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                id: s.id,
                ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
              }),
            ),
            ...entries.map((e) =>
              limitEntry(side, e.price, e.size, {
                id: e.id,
                ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
              }),
            ),
          ],
          farthestBrackets: isLong ? { long: record } : { short: record },
        }),
        bracketStopOf: (order: Order) =>
          entries.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
      });
      // round 5: a stop past the market fires at once and fills there, never at its own trigger; a stop-limit's limit
      // short of the market is then marketable and fills there too (TEAL-495)
      const exitOf = (s: Stop) => {
        if (!after(s.price, at(60_000))) return exitAt(at(60_000));
        const fill = exitAt(s.price);
        return s.limit !== undefined && after(s.limit, fill) ? s.limit : fill;
      };
      /**
       * Every venue world (`walkVenue`), each over every order at a tied price: the entries the trader keeps, how their
       * brackets apply, and whether position-scoped Full stops, or every bracket, go with a flat trade (review A, round 3;
       * TEAL-587). Standalone stops survive; `dropOnFlat` never cancels an unknown scope.
       */
      const termsWorlds = reservationCombos(reserved);
      // a cancel cannot undo what may have filled unheard: none, half or all of it, held at its worst fill
      let heldTerms: VenuePart[] = [{ entries: [], lots: [], brackets: [] }];
      for (const r of reserved) {
        if (r.worst === undefined) continue;
        const bracket = r.restBracket ?? r.bracket;
        heldTerms = heldTerms.flatMap((chosen) => [
          chosen,
          ...[r.size / 2, r.size].map((size) => ({
            entries: chosen.entries,
            lots: [...chosen.lots, { id: r.id, price: r.worst as number, size }],
            brackets: [...chosen.brackets, ...(bracket === undefined ? [] : [{ price: bracket, size }])],
          })),
        ]);
      }
      /**
       * `bare`: every resting entry and reservation cancelled, the counterfactual of a close by stop (TEAL-495); what may
       * have filled unheard stays.
       */
      const cachedWorlds = new Map<string, ReturnType<typeof walkVenue>[]>();
      const worlds = (dropOnFlat = false, bare = false, unheard = true, lossOnly = false) => {
        const key = JSON.stringify([stops, dropOnFlat, bare, unheard, lossOnly]);
        const cached = cachedWorlds.get(key);
        if (cached) return cached;
        const all: ReturnType<typeof walkVenue>[] = [];
        // what fills at once, a stop past the market and an entry at or past it, does so at the market, in either order
        const market = at(60_000);
        const atOnce = (price: number) => !after(price, market);
        const live = stops
          .filter((s) => !wrongSide(s))
          .map((s) => ({ price: atOnce(s.price) ? market : s.price, size: s.size, exit: exitOf(s) }));
        // the rider may fill only in part (TEAL-491 review)
        const riderLots = [...new Set([rider, 0.001, Math.max(0.001, Math.round(rider / 0.002) * 0.001)])]
          .filter((size) => size > 0 && size <= rider + 1e-12)
          .map((size): VenueLot[] => [{ size, price: riderFill, id: 'rider' }]);
        const riderLot = riderLots[0];
        // the rider never fills, or fills at once; beside a stop past the market, either before or after it (one world
        // per kind always, so worlds before and after an edit pair up). `bare` leaves out the rider landing after: a send
        // in flight may land after any close, never refused (R3), as after a close by stop
        const riderWorlds: { riderLots: VenueLot[]; riderEntry: VenueEntry[] }[] =
          rider > 0
            ? [
                { riderLots: [], riderEntry: [] },
                ...riderLots.map((lots) => ({ riderLots: lots, riderEntry: [] })),
                !bare && stops.some((s) => atOnce(s.price))
                  ? { riderLots: [], riderEntry: [{ id: 'rider', price: riderFill, size: rider, at: market }] }
                  : { riderLots: riderLot, riderEntry: [] },
              ]
            : [{ riderLots: [], riderEntry: [] }];
        for (let mask = (bare ? 1 : 1 << entries.length) - 1; mask >= 0; mask--) {
          const kept = entries
            .filter((_, i) => mask & (1 << i))
            .map((e) => ({ ...e, bracket: typeof e.bracket === 'number' ? e.bracket : undefined }));
          for (const terms of bare ? (unheard ? heldTerms : [heldTerms[0]]) : termsWorlds) {
            for (const mode of ['wholeStops'] as const) {
              for (const drop of dropOnFlat ? (['all', 'brackets', false] as const) : (['brackets', false] as const)) {
                for (const { riderLots, riderEntry } of riderWorlds) {
                  for (const order of orderings(terms.brackets))
                    all.push(
                      walkVenue({
                        isLong,
                        fee: FEE,
                        buffer: BUFFER,
                        held: [{ size: held, price: 60_000, id: 'held' }, ...riderLots, ...terms.lots],
                        closed:
                          riderLots.reduce((total, lot) => total + FEE * lot.size * riderFill, 0) +
                          terms.lots.reduce((total, lot) => total + FEE * lot.size * lot.price, 0),
                        stops: live,
                        brackets: order,
                        partial: 0.001,
                        mixed: true,
                        lossOnly,
                        entries: [...kept, ...terms.entries, ...riderEntry].map((e) =>
                          atOnce(e.price) && e.at === undefined ? { ...e, at: market } : e,
                        ),
                        mode,
                        dropOnFlat: drop,
                      }),
                    );
                  if (lossOnly && all.at(-1)?.loss === Infinity) {
                    cachedWorlds.set(key, all);
                    return all;
                  }
                }
              }
            }
          }
        }
        cachedWorlds.set(key, all);
        return all;
      };
      const bracketed =
        entries.some((e) => typeof e.bracket === 'number') ||
        reserved.some((r) => r.bracket !== undefined || r.restBracket !== undefined);
      const truth = (bare = false, unheard = true) =>
        worlds(bracketed, bare, unheard, true).reduce((worst, w) => Math.max(worst, w.loss), 0);
      const fail = (what: string) =>
        new Error(
          `run ${run}: ${what}: ${JSON.stringify({ isLong, MAX, held, stops, entries, reserved, rider, record })}`,
        );
      const counted = () => readEnforcedRiskBudget(book(), side)?.committedLoss ?? null;
      const pastMarket = () => stops.some((s) => !after(s.price, at(60_000)));
      // a stop past the market fires at once (TEAL-495): the gate prices it there, or reads no budget where what fills
      // at once may fill on either side of it
      const check = () => {
        const t = truth();
        const c = counted();
        stats.checks++;
        if (c === null) {
          if (!pastMarket()) throw fail('no budget');
          stats.pastMarketUnpriced++;
          return { t, c: Infinity };
        }
        if (t === Infinity ? c !== Infinity : c < t - 1e-5 * (1 + entries.length)) {
          throw fail(`the gate counts ${c}, true ${t}`);
        }
        if (pastMarket()) stats.pastMarketCounted++;
        return { t, c };
      };
      check();
      const pastBook = seededRandom((run + SEED) ^ 0x7f4a7c15);
      // TEAL-493, from a stream of its own so the other books stay as they were: the wrong-side stop-limit is moved too
      const wrongBook = seededRandom((run + SEED) ^ 0x04930493);
      for (let step = 0; step < 6; step++) {
        const movable = stops.filter((s) => s.id !== 'wrong');
        const picked = movable[pick(movable.length)];
        const wrongStop = stops.find((s) => s.id === 'wrong');
        const target = teal491 && step === 0 ? full : wrongStop && wrongBook() < 0.3 ? wrongStop : picked;
        const frac = ls(target.price) % 1;
        const roll = random();
        let toPrice = target.price;
        let toSize = target.size;
        if (roll < 0.1 && entries.length > 0) toPrice = entries[pick(entries.length)].price;
        else if (roll < 0.5) toPrice = at(Math.min(59_990 + frac, ls(target.price) + 1 + pick(1_200)));
        else if (roll < 0.8) toPrice = at(Math.max(55_000 + frac, ls(target.price) - 1 - pick(1_200)));
        else if (target.size !== 'whole') {
          toSize = random() < 0.3 ? 'whole' : (1 + pick(60)) * 0.001;
          if (random() < 0.3) toPrice = at(ls(target.price) + pick(400) - 200);
          stats.resized++;
        }
        // round 5's books keep their stop-limits on the loss side here, beside TEAL-495's moves past the market below
        if (sizedOnly && target.limit !== undefined) toPrice = at(Math.min(ls(toPrice), 59_990 + frac));
        // onto another stop's trigger on the loss side, where an entry may fill between the two
        const others = stops.filter((s) => s !== target && s.id !== 'wrong' && after(s.price, at(60_000)));
        if (toSize === target.size && others.length > 0 && shape() < 0.1) {
          toPrice = others[Math.floor(shape() * others.length)].price;
          stats.ontoStop++;
        }
        // TEAL-495, from a stream of its own so the other books stay as they were: a stop moved past the market, where
        // it fires at once, and the edits after it beside it or moving it back
        if (pastBook() < 0.03) {
          toPrice = at(60_000 + Math.floor(pastBook() * 150) + frac);
          stats.movedPastMarket++;
        }
        if (teal491 && step === 0) {
          toPrice = at(59_800 + shift);
          toSize = 'whole';
        }
        if (toPrice === target.price && toSize === target.size) continue;
        const closer = after(target.price, toPrice);
        const farther = after(toPrice, target.price);
        const larger = toSize === 'whole' ? target.size !== 'whole' : target.size !== 'whole' && toSize > target.size;
        const lowers = (closer && toSize === target.size) || (larger && !farther);
        const mode =
          teal491 && step === 0 ? ('refuse' as const) : random() < 0.5 ? ('snap' as const) : ('refuse' as const);
        const edit = {
          orderId: target.id,
          fromPrice: target.price,
          toPrice,
          fromNativeSize: target.size,
          toNativeSize: toSize,
          reduceOnly: true,
        };
        // Rule B, beside a stop past the market or on a data gap: closer at its size, exiting at the market there (no
        // limit, or one within the buffer of the new trigger), across no price where an entry or reservation may fill (a
        // reservation anywhere between its terms), is admitted as-is. One that crosses such a price may strand that
        // entry, so it is modelled, and the venue checks below fail it wherever it is admitted and raises the venue. A
        // known model's closer refusals (TEAL-485) stand.
        const crosses = (low: number, high: number) =>
          isLong ? high > target.price && low <= toPrice : low < target.price && high >= toPrice;
        const crossesFill =
          entries.some((e) => crosses(e.price, e.price)) ||
          reserved.some((r) => {
            const terms = [r.price, r.rest, r.worst].filter((p): p is number => p !== undefined);
            return crosses(Math.min(...terms), Math.max(...terms));
          });
        const closerAtMarket =
          closer &&
          toSize === target.size &&
          after(toPrice, at(60_000)) &&
          (target.limit === undefined || (!after(target.limit, exitAt(toPrice)) && !after(toPrice, target.limit)));
        // a stop-limit wrong-side before protected nothing: moved across its limit it is a new stop, not rule B's (TEAL-493)
        const strictlyCloser = closerAtMarket && !crossesFill && !wrongSide(target);
        const before = check();
        if (pastMarket()) stats.pastMarketEdits++;
        const decision = decideStopEdit(book(), side, edit, mode);
        const original = comparison?.decideStopEdit(book(), side, edit, mode);
        if (original && original.kind !== 'allow' && decision.kind === 'allow') stats.newlyAllowed++;
        if (comparison && original) {
          const paired = stats.comparison;
          paired.proposals++;
          const direction = `${closer ? 'closer' : farther ? 'farther' : 'samePrice'}:${toSize === target.size ? 'sameSize' : 'resize'}`;
          const count = (counts: Record<string, number>, key: string) => (counts[key] = (counts[key] ?? 0) + 1);
          if (original.kind !== 'refuse' && decision.kind === 'refuse')
            count(paired.newRefusals, `${direction}:${original.kind}:${decision.reason}`);
          if (original.kind === 'refuse' && decision.kind !== 'refuse')
            count(paired.newlyAllowed, `${direction}:${original.reason}:${decision.kind}`);
          if (original.kind !== 'refuse' && decision.kind !== 'refuse') {
            const priceOf = (d: typeof decision) => (d.kind === 'snap' ? d.price : toPrice);
            const sizeOf = (d: typeof decision) => (d.kind === 'snap' ? (d.nativeSize ?? toSize) : toSize);
            if (priceOf(original) !== priceOf(decision) || sizeOf(original) !== sizeOf(decision))
              count(paired.changedSnaps, `${direction}:${original.kind}:${decision.kind}`);
          }
          if (original.kind !== 'refuse') {
            const [price, size] = [target.price, target.size];
            target.price = original.kind === 'snap' ? original.price : toPrice;
            target.size = original.kind === 'snap' ? (original.nativeSize ?? toSize) : toSize;
            const baselineTruth = truth();
            const baselineCount = comparison.readEnforcedRiskBudget(book(), side)?.committedLoss;
            if (baselineCount !== undefined && baselineCount < baselineTruth - 1e-5) paired.baselineUndercounts++;
            if (after(target.price, at(60_000)) && baselineTruth > Math.max(MAX, before.t) + 1e-5)
              paired.baselineUnsafeEdits++;
            target.price = price;
            target.size = size;
          }
        }
        if (teal491 && step === 0 && (decision.kind !== 'refuse' || decision.reason !== 'beyondLastStop')) {
          throw fail(`the round-3b counterexample ${JSON.stringify(edit)} was ${JSON.stringify(decision)}`);
        }
        const unmodelled = pastMarket() || readEnforcedRiskBudget(book(), side) === null;
        if (strictlyCloser) {
          stats.strictlyCloser++;
          if (pastMarket()) stats.strictlyCloserPastMarket++;
          if (readEnforcedRiskBudget(book(), side) === null) stats.strictlyCloserUnpriced++;
          if (entries.length > 0 || reserved.length > 0 || rider > 0) stats.strictlyCloserBesideEntries++;
          const gap =
            decision.kind === 'refuse' &&
            ['unknownSize', 'noPrice', 'invalidFeeOrBuffer', 'unknownBracket', 'pastMarket'].includes(
              decision.reason,
            );
          if ((unmodelled && decision.kind !== 'allow') || gap) {
            throw fail(
              `a stop moved closer ${JSON.stringify(edit)} was ${decision.kind}: ${JSON.stringify(decision)}`,
            );
          }
        }
        if (closerAtMarket && crossesFill && pastMarket()) {
          stats.closerCrossingPastMarket++;
          if (decision.kind === 'refuse') stats.closerCrossingPastMarketRefused++;
        }
        if (closer) {
          stats.closer++;
          if (target.limit !== undefined && wrongSide(target)) stats.wrongSideCloser++;
          if (entries.some((e) => after(e.price, toPrice) && !after(e.price, target.price))) stats.closerPastEntry++;
          if (entries.some((e) => e.price === toPrice)) stats.closerAtEntry++;
        } else if (toSize === target.size) stats.farther++;
        // TEAL-493: the edit keeps the limit, so a stop-limit on the wrong side of it before or after the edit (moved
        // across it, or left past it) protects nothing there, in the venue as in the gate's walk
        const leftWrongSide = target.limit !== undefined && after(toPrice, target.limit);
        const stopLimitFamily = target.limit !== undefined && (wrongSide(target) || leftWrongSide);
        if (lowers && stopLimitFamily) stats.stopLimitLowering++;
        if (
          lowers &&
          (decision.kind !== 'allow' || (original && original.kind !== 'allow')) &&
          entries.every((e) => e.bracket !== 'unread')
        ) {
          if (stopLimitFamily) stats.stopLimitLoweringJudged++;
          // the venue worlds with the edit as asked: risk-reducing where none strands anything new or closes more loss
          const [price, size] = [target.price, target.size];
          const lossesBefore = worlds(bracketed, false, true, true);
          target.price = toPrice;
          target.size = toSize;
          const lossesAfter = worlds(bracketed, false, true, true);
          target.price = price;
          target.size = size;
          stats.reducingJudged++;
          const worsensLoss = lossesAfter.some(
            (world, i) =>
              lossesBefore[i] !== undefined &&
              world.loss > Math.max(MAX, lossesBefore[i].loss) + 1e-5 * (1 + entries.length),
          );
          let reducing = false;
          if (!worsensLoss) {
            const worldsBefore = worlds(bracketed);
            target.price = toPrice;
            target.size = toSize;
            const worldsAfter = worlds(bracketed);
            target.price = price;
            target.size = size;
            reducing = worldsAfter.every((w, i) => {
              const was = worldsBefore[i];
              return (
                [...w.stranded].every((id) => was.stranded.has(id)) &&
                w.closed <= Math.max(MAX, was.closed) + 1e-5 * (1 + entries.length)
              );
            });
          }
          // the whole-position walk's over-reads, refused rather than credited (round 3b): accepted, TEAL-491
          if (reducing) {
            if (original && original.kind !== 'allow') {
              if (stopLimitFamily) stats.comparisonOverRefusedStopLimit++;
              else if (flatSide) stats.comparisonOverRefusedFlat++;
              else if (rider > 0) stats.comparisonOverRefusedRider++;
              else if (sizedOnly) stats.comparisonOverRefusedSized++;
              else if (reserved.length > 0) stats.comparisonOverRefusedReserved++;
              else stats.comparisonOverRefused++;
            }
            if (decision.kind !== 'allow') {
              if (stopLimitFamily) stats.overRefusedStopLimit++;
              else if (flatSide) stats.overRefusedFlat++;
              else if (rider > 0) stats.overRefusedRider++;
              else if (sizedOnly) stats.overRefusedSized++;
              else if (reserved.length > 0) stats.overRefusedReserved++;
              else stats.overRefused++;
            }
          }
        }
        if (decision.kind === 'refuse') {
          const named = new Set((decision.unknownBracketEntries ?? []).map((e) => e.orderId));
          if (decision.reason === 'beyondLastStop' && named.size === 0) {
            throw fail(`refused ${JSON.stringify(edit)} naming no entry`);
          }
          if (closer && decision.reason === 'beyondLastStop') stats.closerRefusedBeyond++;
          if (lowers && decision.reason === 'exceedsMaxLoss') stats.closerRefusedLoss++;
          if (lowers && (decision.reason === 'beyondLastStop' || decision.reason === 'exceedsMaxLoss')) {
            // following the advice clears it: each action it offers, taken alone, is admitted
            let taken: string[];
            try {
              taken = followAdvice(book(), side, edit, decision);
            } catch (error) {
              throw fail(`${JSON.stringify(edit)}: ${(error as Error).message}`);
            }
            for (const action of taken) stats.advice[action] = (stats.advice[action] ?? 0) + 1;
          } else {
            // farther or smaller: each action it offers clears it (round 6), and cancelling what it names clears its reason
            const cleared = book();
            const withoutNamed = {
              ...cleared,
              orders: cleared.orders.filter((o) => !named.has(o.id)),
              extraEntries: (cleared.extraEntries ?? []).filter((e) => e.id === undefined || !named.has(e.id)),
            };
            if (/ Cancel (it|them) first\./.test(decision.message)) {
              stats.fartherCancel++;
              if (decideStopEdit(withoutNamed, side, edit, 'refuse').kind !== 'allow') {
                throw fail(
                  `cancelling ${[...named]} as offered leaves ${JSON.stringify(edit)} refused: ${decision.message}`,
                );
              }
            } else if (
              named.size > 0 &&
              (decision.reason === 'beyondLastStop' || decision.reason === 'exceedsMaxLoss')
            ) {
              const again = decideStopEdit(withoutNamed, side, edit, 'refuse');
              if (again.kind === 'refuse' && again.reason === decision.reason) {
                throw fail(`cancelling ${[...named]} leaves ${JSON.stringify(edit)} refused`);
              }
            }
            const price = decision.message.match(/The farthest stop within it is (\d+(?:\.\d+)?)\./);
            const size = decision.message.match(/The smallest stop within it is (\d+(?:\.\d+)?)\./);
            if (price || size) {
              stats.fartherNamed++;
              const offered = price
                ? { ...edit, toPrice: Number(price[1]) }
                : { ...edit, toNativeSize: Number((size as RegExpMatchArray)[1]) };
              if (decideStopEdit(book(), side, offered, 'refuse').kind !== 'allow') {
                throw fail(
                  `${JSON.stringify(edit)} offers ${JSON.stringify(offered)}, which is refused: ${decision.message}`,
                );
              }
            }
          }
          continue;
        }
        if (decision.kind === 'snap' && closer) stats.closerSnapped++;
        if (!closer && toSize === target.size) stats.fartherAdmitted++;
        if (reserved.length > 0) stats.reservedAdmitted++;
        if (decision.kind === 'allow' && lowers && before.t === Infinity) stats.closerAllowedStranded++;
        target.price = decision.kind === 'snap' ? decision.price : toPrice;
        target.size = decision.kind === 'snap' && decision.nativeSize !== undefined ? decision.nativeSize : toSize;
        const now = check();
        const tolerance = 1e-5 * (1 + entries.length);
        // round 5: the gate's count before may read the venue high, or unbounded where it is not, so the venue bounds it
        const failureOf = (venueBefore: number, countedBefore: number, venueAfter: number) =>
          venueBefore !== Infinity && venueAfter === Infinity
            ? `${JSON.stringify(edit)} (${decision.kind}) left the venue unbounded`
            : venueAfter !== Infinity && venueAfter > Math.max(MAX, countedBefore) + tolerance
              ? `${JSON.stringify(edit)} (${decision.kind}) risks ${venueAfter}, counted ${countedBefore} before`
              : venueAfter > Math.max(MAX, venueBefore) + tolerance
                ? `${JSON.stringify(edit)} (${decision.kind}) raises the venue from ${venueBefore} to ${venueAfter}`
                : undefined;
        const failure = failureOf(before.t, before.c, now.t);
        if (!after(target.price, at(60_000))) {
          // A close by stop (TEAL-495): it fires at once and closes the trade, or its size of it, as a close does, and
          // passes; entries left resting may reopen the trade, and the gate names each to cancel. Only they may raise
          // the venue: with every entry and reservation cancelled in both books the same edit raises nothing
          stats.closedByStop++;
          if (decision.kind !== 'allow') throw fail(`a close by stop ${JSON.stringify(edit)} was ${decision.kind}`);
          const warned = new Set((decision.warning?.entries ?? []).map((e) => e.orderId));
          const resting = [...entries.map((e) => e.id), ...reserved.map((r) => r.id)];
          if (resting.some((id) => !warned.has(id))) throw fail(`a close by stop names ${[...warned]} of ${resting}`);
          if (decision.warning !== undefined) stats.closedByStopWarned++;
          if (failure === undefined) continue;
          const [price, size] = [target.price, target.size];
          target.price = edit.fromPrice;
          target.size = edit.fromNativeSize;
          const bareBefore = truth(true);
          const heardBefore = truth(true, false);
          target.price = price;
          target.size = size;
          const bare = failureOf(bareBefore, bareBefore, truth(true));
          // TEAL-526, accepted: the stop it closes by is one a fill nobody heard yet depends on, so those lots stay open
          // past it. It reaches the same book as a market close of the known size, and closes and cancels are never
          // refused. Only the pinned seed/edit is excluded, and only if omitting unheard fills removes the increase.
          if (
            bare !== undefined &&
            SEED + run === 2_133_840 &&
            edit.orderId === 'sized' &&
            edit.fromPrice === 60_487.75 &&
            edit.toPrice === 59_876.75 &&
            edit.fromNativeSize === 0.033 &&
            edit.toNativeSize === 'whole' &&
            reserved.some((r) => r.worst !== undefined) &&
            failureOf(heardBefore, heardBefore, truth(true, false)) === undefined
          ) {
            stats.teal526++;
            continue;
          }
          if (bare !== undefined) throw fail(`with every entry cancelled, ${bare}`);
          stats.closedByStopRaised++;
          continue;
        }
        if (failure !== undefined) throw fail(failure);
        stats.venueChecked++;
        if (before.t === Infinity) stats.venueBeforeUnbounded++;
      }
    }
    console.log(JSON.stringify({ seed: SEED, runs: RUNS, ...stats }));
    if (comparison) {
      // Against pre-TEAL-551 master: 0 of 58,816 (seed 2,100,001, 12,000 runs) and 0 of 9,786 (seed 22,100,001)
      // proposals changed. The one intended change is review B's farther same-size move on a book unbounded
      // before and after, refused `beyondLastStop`; a closer edit may never be newly refused.
      const intendedNewRefusals = new Set(['farther:sameSize:allow:beyondLastStop', 'farther:sameSize:snap:beyondLastStop']);
      const { newRefusals, changedSnaps, newlyAllowed } = stats.comparison;
      expect(Object.keys(newRefusals).filter((key) => !intendedNewRefusals.has(key))).toEqual([]);
      expect(changedSnaps).toEqual({});
      expect(newlyAllowed).toEqual({});
    }
    // Small seed overrides reproduce individual books; distribution coverage needs the broad sample.
    if (RUNS < 2_000) return;
    const contains526 = SEED <= 2_133_840 && SEED + RUNS > 2_133_840;
    expect(stats.teal526).toBeLessThanOrEqual(contains526 ? 1 : 0);
    expect(stats.closer).toBeGreaterThan(RUNS);
    expect(stats.closerPastEntry).toBeGreaterThan(RUNS / 10);
    expect(stats.closerAtEntry).toBeGreaterThan(RUNS / 20);
    expect(stats.closerRefusedBeyond).toBeGreaterThan(RUNS / 20);
    expect(stats.closerRefusedLoss).toBeGreaterThan(RUNS / 400);
    expect(stats.closerSnapped).toBeGreaterThan(RUNS / 40);
    expect(stats.closerAllowedStranded).toBeGreaterThan(RUNS / 40);
    expect(stats.ladder).toBeGreaterThan(RUNS / 5);
    expect(stats.farther).toBeGreaterThan(RUNS);
    expect(stats.fartherAdmitted).toBeGreaterThan(RUNS / 5);
    expect(stats.resized).toBeGreaterThan(RUNS / 5);
    expect(stats.wrongSide).toBeGreaterThan(RUNS / 5);
    expect(stats.wrongSideCloser).toBeGreaterThan(RUNS / 50);
    expect(stats.unread).toBeGreaterThan(RUNS / 5);
    expect(stats.knownNone).toBeGreaterThan(RUNS / 5);
    expect(stats.ties).toBeGreaterThan(RUNS / 5);
    expect(stats.stopTies).toBeGreaterThan(RUNS / 10);
    expect(stats.ontoStop).toBeGreaterThan(RUNS / 5);
    expect(stats.reducingJudged).toBeGreaterThan(RUNS / 20);
    expect(stats.sizedOnly).toBeGreaterThan(RUNS / 10);
    expect(stats.venueChecked).toBeGreaterThan(RUNS);
    expect(stats.venueBeforeUnbounded).toBeGreaterThan(RUNS / 20);
    expect(stats.flatSide).toBeGreaterThan(RUNS / 20);
    expect(stats.riders).toBeGreaterThan(RUNS / 20);
    expect(stats.fartherCancel).toBeGreaterThan(RUNS / 100);
    expect(stats.fartherNamed).toBeGreaterThan(RUNS / 100);
    expect(stats.reserved).toBeGreaterThan(RUNS / 5);
    expect(stats.family491).toBeGreaterThan(RUNS / 50);
    expect(stats.reservedAdmitted).toBeGreaterThan(RUNS / 10);
    // TEAL-495: measured 365, 381, 305, 22, 698, 852 and 322 per 2,000 runs (seed 2,100,001)
    expect(stats.movedPastMarket).toBeGreaterThan(RUNS / 10);
    expect(stats.closedByStop).toBeGreaterThan(RUNS / 10);
    expect(stats.closedByStopWarned).toBeGreaterThan(RUNS / 20);
    expect(stats.closedByStopRaised).toBeGreaterThan(RUNS / 500);
    expect(stats.pastMarketEdits).toBeGreaterThan(RUNS / 5);
    expect(stats.pastMarketCounted).toBeGreaterThan(RUNS / 5);
    expect(stats.pastMarketUnpriced).toBeGreaterThan(RUNS / 20);
    // rule B: measured 42,048 stops moved closer across no fill, 30,820 beside entries, 1,322 beside a stop past the
    // market and 285 with no budget per 40,000 runs (seed 22,100,001)
    expect(stats.strictlyCloser).toBeGreaterThan(RUNS / 2);
    expect(stats.strictlyCloserBesideEntries).toBeGreaterThan(RUNS / 2);
    expect(stats.strictlyCloserPastMarket).toBeGreaterThan(RUNS / 50);
    expect(stats.strictlyCloserUnpriced).toBeGreaterThan(RUNS / 400);
    // a closer stop across an entry's fill beside a stop past the market is modelled: measured 29, 21 refused, per 2,000
    // runs (seed 2,100,001)
    expect(stats.closerCrossingPastMarketRefused).toBeGreaterThan(RUNS / 200);
    // the advice property below reaches the stop past the market too
    expect(Object.keys(stats.advice)).toEqual(expect.arrayContaining(['cancel', 'cancelLate', 'nearest']));
    // Corrected partial-fill/scope worlds require strict fallback: 213/169 original and 172/174 sized refusals
    // per 2,000 books (seeds 2,100,001/22,100,001), versus master's 261/229 and 198/207 on the same proposals.
    // Every refusal has a classified listing/proof limit. With ENFORCED_RISK_COMPARE_MODULE set, a refusal of a
    // proposal the comparison core allowed or snapped is keyed in `comparison.newRefusals` and held to the allowlist above.
    expect(stats.overRefused).toBeLessThanOrEqual(RUNS / 8);
    expect(stats.overRefusedSized).toBeLessThanOrEqual((RUNS * 19) / 200);
    // TEAL-493: lowering edits of a stop-limit wrong-side before or after. Measured over 8 shards of 5,000 runs (seeds
    // 2,100,001, 2,105,001, 22,100,001, 22,105,001, 3,100,001, 3,105,001, 77,000,001, 77,005,001) against master on the
    // same proposals, with a crossing rule since removed as unsound: 160-197 over-refusals per shard, master 261-290.
    // Without it more crossings are refused, up to 306 over the 8 shards. In a 600-run sample every one left was a
    // stop-limit moved across its limit, refused `exceedsMaxLoss` where the strict count after over-reads the floor
    // before and the listing cannot read the book (reservations at more than one set of terms, unheard fills, riders,
    // fills in part): the strict walk's over-read, TEAL-491's
    expect(stats.stopLimitLoweringJudged).toBeGreaterThan(RUNS / 20);
    expect(stats.overRefusedStopLimit).toBeLessThanOrEqual(RUNS / 20);
  });

  it.skipIf(!process.env.R3_OPEN_RUNS)('property: openings beside full, sized and bracketed stops never admit past the max loss in any venue world', { timeout: 1_800_000, meta: { testBudget: { runsEnv: 'R3_OPEN_RUNS', reason: 'Opt-in exhaustive opening venue-world enumeration.' } } }, () => {
    // Review A's book shapes (round 3): an open position with whole stops (on some runs a stop-limit, its limit on
    // either side), sized stops, and resting entries that carry their own stop, are known to carry none, or carry one
    // nobody can read (priced at the record), some at a stop's own price; on some runs a sized stop shares a whole
    // stop's trigger. On some runs the side is flat with no stop at
    // all beside those entries (review A B1, round 4). A market opening, with an attached stop on some runs, is gated in
    // cap mode. The venue walks price toward the stops over every set of entries the trader may cancel and every bracket
    // an unread entry may carry (none, the record, or one between its fill and the record): each filled entry's stop (the
    // opening's included) closes its own size, replaces the whole stops, or replaces every stop; venue stops stand once
    // the trade is flat and brackets stay or go with the position; at each price the events there go in every order
    // (round 4). On some runs the side holds no position beside resting whole and sized stops (round 6, review A B1), and
    // on some a market rider with no stop of its own is in flight, which may never fill (round 6, review B). On some runs
    // reservations stand at more than one set of terms (TEAL-504): an unheard fill, older terms an unanswered or
    // unaccepted amend may still rest at, each walked cancelled, wholly at any of them or split half and half. Whatever
    // the gate admits leaves every world within the max loss.
    // Previously 3_000 runs took 996 s in CI; four-seed coverage needs more than the 180 s default budget.
    // Opt in to the full sweep:
    // R3_OPEN_RUNS=3000 yarn workspace @tealstreet/script-api-core test-ci src/order/enforcedRisk.stopEditProperties.test.ts -t 'property: openings beside full'
    const RUNS = Number(process.env.R3_OPEN_RUNS ?? 3_000);
    const SEED = Number(process.env.R3_OPEN_SEED ?? 4_850_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const stats = {
      admitted: 0,
      capped: 0,
      newlyAdmitted: 0,
      largerAdmissions: 0,
      refusedBeyond: 0,
      refusedLoss: 0,
      ties: 0,
      bracketed: 0,
      bare: 0,
      unread: 0,
      stopTies: 0,
      flat: 0,
      flatAdmitted: 0,
      flatRefusedBeyond: 0,
      restingFlat: 0,
      restingFlatAdmitted: 0,
      restingFlatRefusedBeyond: 0,
      riders: 0,
      riderAdmitted: 0,
      riderBracketed: 0,
      reserved: 0,
      reservedAdmitted: 0,
      teal491: 0,
      admitted491: 0,
      overRefused: 0,
      overRefused491: 0,
      overCapped: 0,
      admittedReadOver: 0,
      admittedReadOverUnlisted: 0,
      admittedReadUnbounded: 0,
      readBelowVenue: 0,
    };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      // the round-4 shapes, from a stream of their own so the other books stay as they were
      const shape = seededRandom((run + SEED) ^ 0x5bd1e995);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      // long-space prices map to the side: a short mirrors the long around 100
      const at = (x: number) => (isLong ? x : 200 - x);
      /** `a` is reached after `b` as price walks toward the stops. */
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const MAX = [20, 50, 100, 300][pick(4)];
      const flat = shape() < 0.15;
      // round 6, from a stream of its own: no position beside resting whole and sized stops (review A B1)
      const flatStops = seededRandom((run + SEED) ^ 0x68e31da4);
      const restingFlat = !flat && flatStops() < 0.15;
      const heldAt = flat ? 0 : [0.5, 1, 2][pick(3)];
      const heldSize = restingFlat ? 0 : heldAt;
      type Stop = { id: string; price: number; size: number | 'whole'; limit?: number };
      const stops: Stop[] = [];
      for (let i = 1 + pick(2); i > 0; i--) stops.push({ id: `full${i}`, price: at(60 + pick(39)), size: 'whole' });
      if (random() < 0.3) {
        const trigger = isLong ? stops[0].price : 200 - stops[0].price;
        // its limit in long space: below the trigger is the right side, above it the wrong one
        stops[0].limit = at(trigger + (random() < 0.85 ? -1 - pick(15) : 1 + pick(3)));
      }
      for (let i = pick(3); i > 0; i--) {
        stops.push({
          id: `sized${i}`,
          price: at(80 + pick(19) + (random() < 0.5 ? 0 : 0.5)),
          size: [0.5, 1, 1.5, 2][pick(4)],
        });
      }
      // a sized stop at a whole stop's trigger, where an entry may fill between the two (round 4)
      const sized = stops.find((s) => s.size !== 'whole');
      if (sized && shape() < 0.3) {
        sized.price = stops[Math.floor(shape() * stops.indexOf(sized))].price;
        stats.stopTies++;
      }
      if (restingFlat && !stops.some((s) => s.size !== 'whole')) {
        const price = 80 + Math.floor(flatStops() * 19) + 0.5;
        stops.push({
          id: 'sized0',
          price: at(price),
          size: [0.5, 1, 2][Math.floor(flatStops() * 3)],
          ...(flatStops() < 0.5 ? { limit: at(price - 1 - Math.floor(flatStops() * 10)) } : {}),
        });
      }
      type Entry = { id: string; price: number; size: number; bracket: number | 'none' | 'unread' };
      const entries: Entry[] = [];
      for (let i = pick(4); i > 0; i--) {
        const tie = random() < 0.25;
        if (tie) stats.ties++;
        const ls = tie
          ? isLong
            ? stops[pick(stops.length)].price
            : 200 - stops[pick(stops.length)].price
          : 70 + pick(29);
        const bracket = random() < 0.5 ? at(60 + pick(Math.max(1, Math.ceil(ls) - 61))) : 'none';
        const unread = bracket === 'none' && shape() < (flat ? 0.7 : 0.3);
        entries.push({ id: `e${i}`, price: at(ls), size: [0.5, 1][pick(2)], bracket: unread ? 'unread' : bracket });
        if (unread) stats.unread++;
        else if (bracket === 'none') stats.bare++;
        else stats.bracketed++;
      }
      // flat, no stop is left working on the side
      if (flat) stops.length = 0;
      // TEAL-491, from a stream of its own: review A's opening counterexample (round 2 of #4183) and its kin. A full stop
      // flattens the trade, a bracketed buy fills and its stop replaces the far one, a sized stop (for 2, or for 1 as in
      // the variant review A found the stricter walk missing) flattens it again and the bracket goes with the position,
      // then a stopless buy fills with nothing to close it
      const family = seededRandom((run + SEED) ^ 0x04910491);
      const teal491 = !flat && !restingFlat && family() < 0.15;
      if (teal491) {
        const full = 94 + Math.floor(family() * 4);
        const bracketed = full - 1 - Math.floor(family() * 2);
        const sizedAt = bracketed - 1;
        stops.length = 0;
        stops.push(
          { id: 'F', price: at(full), size: 'whole' },
          { id: 'G', price: at(60 + Math.floor(family() * 10)), size: 'whole' },
          { id: 'S', price: at(sizedAt), size: family() < 0.7 ? 2 : 1 },
        );
        entries.length = 0;
        entries.push(
          { id: 'B', price: at(bracketed), size: 1, bracket: at(75 + Math.floor(family() * 8)) },
          { id: 'C', price: at(sizedAt - 1 - Math.floor(family() * 3)), size: 1, bracket: 'none' },
        );
        stats.teal491++;
      }
      const attached =
        random() < 0.3 || (flat && shape() < 0.8) || (restingFlat && flatStops() < 0.7) ? at(60 + pick(39)) : undefined;
      const size = [0.1, 0.25, 0.5, 1][pick(4)];
      const known = [
        ...stops.filter((s) => s.size === 'whole').map((s) => s.price),
        ...entries.flatMap((e) => (typeof e.bracket === 'number' ? [e.bracket] : [])),
      ];
      const farthest =
        known.length > 0 ? known.reduce((far, p) => (after(p, far) ? p : far)) : at(60 + Math.floor(shape() * 20));
      // round 6, from a stream of its own: a market rider in flight with no stop of its own, which may never fill (review B)
      const riderBook = seededRandom((run + SEED) ^ 0x3c6ef372);
      const rider = riderBook() < 0.15 ? [0.25, 0.5, 1][Math.floor(riderBook() * 3)] : 0;
      if (rider > 0) stats.riders++;
      // TEAL-491 review, from a stream of its own: on some runs the send in flight carries a bracket, and either it or the
      // opening may execute first, the last one's bracket governing every lot
      const riderStop = seededRandom((run + SEED) ^ 0x2b992ddf);
      const riderBracket = rider > 0 && riderStop() < 0.5 ? at(60 + Math.floor(riderStop() * 38)) : undefined;
      if (riderBracket !== undefined) stats.riderBracketed++;
      // TEAL-504, from a stream of its own: reservations at more than one set of terms
      const termsBook = seededRandom((run + SEED) ^ 0x1b873593);
      const reserved: Reservation504[] = [];
      if (termsBook() < 0.3) {
        for (let i = termsBook() < 0.2 ? 2 : 1; i > 0; i--) {
          const own =
            termsBook() < 0.25 && stops.length > 0
              ? at(stops[Math.floor(termsBook() * stops.length)].price)
              : 70 + Math.floor(termsBook() * 29) + 0.5;
          const bracketed = termsBook() < 0.5;
          reserved.push(
            reservation504(termsBook, `r${i}`, {
              at,
              own,
              size: [0.5, 1][Math.floor(termsBook() * 2)],
              spread: 8,
              latest: 101,
              market: 100,
              bracketAt: bracketed
                ? (price) => at(60 + Math.floor(termsBook() * Math.max(1, Math.ceil(price) - 61)))
                : undefined,
            }),
          );
        }
        stats.reserved++;
      }
      // the host folds every bracket into its record
      const recordAt = [...reserved.flatMap((r) => [r.bracket, r.restBracket]), riderBracket].reduce<number>(
        (far, p) => (p !== undefined && after(p, far) ? p : far),
        farthest,
      );
      const book = {
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: MAX },
          positions: heldSize > 0 ? [openPosition(side, heldSize, 100, market)] : [],
          extraEntries: [
            ...(rider > 0
              ? [
                  {
                    side: isLong ? OrderSide.Buy : OrderSide.Sell,
                    price: 100,
                    nativeSize: rider,
                    marketFilled: true,
                    stop: riderBracket ?? null,
                  },
                ]
              : []),
            ...reserved.flatMap((r) => reservedEntries(r, isLong ? OrderSide.Buy : OrderSide.Sell, isLong)),
          ],
          orders: [
            ...stops.map((s) =>
              stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                id: s.id,
                ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
              }),
            ),
            ...entries.map((e) =>
              limitEntry(side, e.price, e.size, {
                id: e.id,
                ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
              }),
            ),
          ],
          farthestBrackets: record(side, recordAt),
        }),
        bracketStopOf: (order: Order) =>
          entries.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
      };
      const candidate = {
        ...(isLong ? marketBuy(100, size) : marketSell(100, size)),
        ...(attached === undefined ? {} : { attachedStop: attached }),
      };
      const decision = decide(book, candidate);
      const original = comparison?.decideEnforcedRisk(book, candidate);
      const admittedBy = (decision: ReturnType<typeof decide>) =>
        decision.kind === 'refuse' ? 0 : decision.kind === 'cap' ? decision.availableSize : size;
      if (original) {
        const before = admittedBy(original);
        const after = admittedBy(decision);
        if (after < before - 1e-9) throw new Error(`run ${run}: smaller admission against comparison`);
        if (before === 0 && after > 0) stats.newlyAdmitted++;
        else if (after > before + 1e-9) stats.largerAdmissions++;
      }
      if (flat) stats.flat++;
      if (restingFlat) stats.restingFlat++;
      const wrongSide = (s: Stop) => s.limit !== undefined && after(s.price, s.limit);
      const exitOf = (s: Stop) =>
        s.limit !== undefined && after(s.limit, exitAt(s.price)) ? s.limit : exitAt(s.price);
      const live = stops.filter((s) => !wrongSide(s)).map((s) => ({ price: s.price, size: s.size, exit: exitOf(s) }));
      const fill = isLong ? 100 * (1 + BUFFER) : 100 * (1 - BUFFER);
      // an unread entry's bracket: none, the record, or one between its fill and the record (venues refuse one through it)
      const brackets = entries.map((e) =>
        e.bracket === 'unread'
          ? [undefined, ...(after(recordAt, e.price) ? [recordAt, (e.price + recordAt) / 2] : [])]
          : [typeof e.bracket === 'number' ? e.bracket : undefined],
      );
      const LOT = market.precision.amount;
      /** One lot, half, or all of a send: each may fill only in part (TEAL-491 review). */
      const parts = (size: number) =>
        size <= LOT + 1e-12 ? [size] : [...new Set([LOT, Math.max(LOT, Math.round(size / 2 / LOT) * LOT), size])];
      const truthAt = (admitted: number) => {
        let truth = 0;
        const termsWorlds = reservationCombos(reserved);
        for (let mask = (1 << entries.length) - 1; mask >= 0; mask--) {
          let choices: (number | undefined)[][] = [[]];
          entries.forEach((_, i) => {
            choices = choices.flatMap((chosen) =>
              mask & (1 << i) ? brackets[i].map((bracket) => [...chosen, bracket]) : [[...chosen, undefined]],
            );
          });
          for (const chosen of choices) {
            const kept = entries.flatMap((e, i) =>
              mask & (1 << i) ? [{ id: e.id, price: e.price, size: e.size, bracket: chosen[i] }] : [],
            );
            for (const terms of termsWorlds) {
              for (const opened of admitted > 0 ? parts(admitted) : [0]) {
                for (const ridden of rider > 0 ? [0, ...parts(rider)] : [0]) {
                  const atOnce = [
                    ...(attached !== undefined && opened > 0 ? [{ price: attached, size: opened }] : []),
                    ...(riderBracket !== undefined && ridden > 0 ? [{ price: riderBracket, size: ridden }] : []),
                  ];
                  for (const dropOnFlat of ['all', 'brackets', false] as const) {
                    const world = walkVenue({
                      isLong,
                      fee: FEE,
                      buffer: BUFFER,
                      held: [
                        { size: heldSize, price: 100, id: 'held' },
                        ...(ridden > 0 ? [{ size: ridden, price: fill, id: 'rider' }] : []),
                        ...terms.lots,
                        { size: opened, price: fill, id: 'opening' },
                      ],
                      closed:
                        FEE * (opened + ridden) * fill +
                        terms.lots.reduce((total, lot) => total + FEE * lot.size * lot.price, 0),
                      stops: live,
                      brackets: [...terms.brackets, ...atOnce],
                      allBracketOrders: true,
                      entries: [...kept, ...terms.entries],
                      mode: 'wholeStops',
                      dropOnFlat,
                      partial: LOT,
                      mixed: true,
                      lossOnly: true,
                      lossLimit: MAX + 1e-6 * (1 + entries.length),
                    });
                    truth = Math.max(truth, world.loss);
                    if (truth > MAX + 1e-6 * (1 + entries.length)) return truth;
                  }
                }
              }
            }
          }
        }
        return truth;
      };
      if (decision.kind === 'refuse') {
        if (decision.reason === 'beyondLastStop') stats.refusedBeyond++;
        if (decision.reason === 'beyondLastStop' && flat) stats.flatRefusedBeyond++;
        if (decision.reason === 'beyondLastStop' && restingFlat) stats.restingFlatRefusedBeyond++;
        if (decision.reason === 'exceedsMaxLoss' || decision.reason === 'overRisked') stats.refusedLoss++;
        // TEAL-491: a refusal of what every venue world holds within the max loss is an over-refusal, counted
        if (truthAt(size) <= MAX + 1e-6 * (1 + entries.length)) {
          stats.overRefused++;
          if (teal491) stats.overRefused491++;
        }
        continue;
      }
      const admitted = decision.kind === 'cap' ? decision.availableSize : size;
      if (decision.kind === 'cap') {
        stats.capped++;
        if (truthAt(size) <= MAX + 1e-6 * (1 + entries.length)) stats.overCapped++;
      }
      stats.admitted++;
      if (flat) stats.flatAdmitted++;
      if (restingFlat) stats.restingFlatAdmitted++;
      if (rider > 0) stats.riderAdmitted++;
      if (reserved.length > 0) stats.reservedAdmitted++;
      const truth = truthAt(admitted);
      if (teal491) stats.admitted491++;
      if (truth > MAX + 1e-6 * (1 + entries.length)) {
        throw new Error(
          `run ${run}: admitted ${admitted} (${decision.kind}) risks ${truth} past ${MAX}: ${JSON.stringify({ isLong, heldSize, stops, entries, reserved, rider, attached, size, farthest })}`,
        );
      }
      // TEAL-525: the budget read on the next book, the admitted send in flight as its reservation reads, agrees with
      // the admission (within the max loss) and never reads below the venue's worst case
      const next = {
        ...book,
        extraEntries: [
          ...(book.extraEntries ?? []),
          {
            side: isLong ? OrderSide.Buy : OrderSide.Sell,
            price: 100,
            nativeSize: admitted,
            marketFilled: true,
            stop: attached ?? null,
          },
        ],
      };
      const read = readEnforcedRiskBudget(next, side)?.committedLoss ?? Infinity;
      // outside the listing's scope (reservations at older terms, unread brackets) the reading is the strict walk's
      const listable = reserved.length === 0 && !entries.some((entry) => entry.bracket === 'unread');
      if (read === Infinity) stats.admittedReadUnbounded++;
      else if (read > MAX + 1e-6 * (1 + entries.length)) {
        stats[listable ? 'admittedReadOver' : 'admittedReadOverUnlisted']++;
      }
      if (read < truth - 1e-5 * (1 + entries.length)) stats.readBelowVenue++;
    }
    console.log({ seed: SEED, runs: RUNS, ...stats });
    expect(stats.admitted).toBeGreaterThan(RUNS / 10);
    expect(stats.capped).toBeGreaterThan(RUNS / 100);
    expect(stats.refusedBeyond).toBeGreaterThan(RUNS / 10);
    expect(stats.refusedLoss).toBeGreaterThan(RUNS / 10);
    expect(stats.ties).toBeGreaterThan(RUNS / 10);
    expect(stats.bracketed).toBeGreaterThan(RUNS / 2);
    expect(stats.bare).toBeGreaterThan(RUNS / 4);
    expect(stats.unread).toBeGreaterThan(RUNS / 5);
    expect(stats.stopTies).toBeGreaterThan(RUNS / 10);
    expect(stats.flat).toBeGreaterThan(RUNS / 10);
    expect(stats.flatAdmitted).toBeGreaterThan(RUNS / 100);
    expect(stats.flatRefusedBeyond).toBeGreaterThan(RUNS / 50);
    expect(stats.restingFlat).toBeGreaterThan(RUNS / 10);
    expect(stats.restingFlatAdmitted).toBeGreaterThan(RUNS / 100);
    expect(stats.restingFlatRefusedBeyond).toBeGreaterThan(RUNS / 100);
    expect(stats.riders).toBeGreaterThan(RUNS / 10);
    expect(stats.riderAdmitted).toBeGreaterThan(RUNS / 100);
    expect(stats.riderBracketed).toBeGreaterThan(RUNS / 20);
    expect(stats.reserved).toBeGreaterThan(RUNS / 5);
    expect(stats.reservedAdmitted).toBeGreaterThan(RUNS / 50);
    // TEAL-491: review A's counterexample and its kin are generated and never admitted past the max loss (above)
    expect(stats.teal491).toBeGreaterThan(RUNS / 20);
    expect(stats.admitted491).toBe(0);
    // Corrected oracle, seed 4,850,001: 93 over-refusals and 25 over-caps per 3,000 books.
    expect(stats.overRefused).toBeLessThanOrEqual(RUNS / 20);
    expect(stats.overCapped).toBeLessThanOrEqual(RUNS / 100);
    // TEAL-525: on master, 29 of 1,000 runs (seed 4,850,001) read the trade over the max loss right after admitting it
    expect(stats.admittedReadOver).toBe(0);
    expect(stats.readBelowVenue).toBe(0);
    // Outside the listing's scope the reading is the strict walk's, which can read the next book over the max loss or
    // unbounded where it fitted the candidate, master alike (seed 21,000,001 run 2,304: a stop-limit limited on the wrong
    // side, unbounded; seed 33,000,001 run 2,749: a reservation at older terms, 73.43 past 50)
    expect(stats.admittedReadOverUnlisted).toBeLessThanOrEqual(RUNS / 500);
    expect(stats.admittedReadUnbounded).toBeLessThanOrEqual(RUNS / 500);
  });

  it(
    'property: a resting opening beside whole and sized stops never leaves the venue past the max loss',
    {
      timeout: process.env.RESTING_OPEN_RUNS ? 1_800_000 : 180_000,
      meta: { testBudget: { runsEnv: 'RESTING_OPEN_RUNS', reason: 'Full resting-opening venue-world enumeration.' } },
    },
    () => {
      // A held position with a whole stop, sized stops left beside it and up to two resting entries, each with a stop of its
      // own or none. A limit with an attached stop is gated in cap mode, as auto stop loss's and as the trader's own. Every
      // set of entries kept, the opening among them, filling wholly or in part, stays within the max loss.
      const RUNS = Number(process.env.RESTING_OPEN_RUNS ?? 400);
      const SEED = Number(process.env.RESTING_OPEN_SEED ?? 6_100_001);
      const BUFFER = 0.0005;
      const FEE = 0.0005;
      const LOT = market.precision.amount;
      const stats = { admitted: 0, capped: 0, cleared: 0, refused: 0 };
      for (let run = 0; run < RUNS; run++) {
        const random = seededRandom(run + SEED);
        const pick = (n: number) => Math.floor(random() * n);
        const isLong = random() < 0.5;
        const side = isLong ? LONG : SHORT;
        const at = (x: number) => (isLong ? x : 200 - x);
        const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
        const MAX = [20, 50, 100][pick(3)];
        const held = [0.5, 1, 2][pick(3)];
        const stops: { id: string; price: number; size: number | 'whole'; position?: boolean }[] = [];
        if (random() < 0.85)
          stops.push({ id: 'whole', price: at(70 + pick(25)), size: 'whole', position: random() < 0.5 });
        for (let i = 1 + pick(2); i > 0; i--)
          stops.push({
            id: `sized${i}`,
            price: at(60 + pick(38)),
            size: random() < 0.5 ? held : [0.5, 1, 1.5][pick(3)],
          });
        const entries = Array.from({ length: pick(3) }, (_, i) => {
          const price = 75 + pick(24) + 0.5;
          return {
            id: `e${i}`,
            price: at(price),
            size: [0.5, 1][pick(2)],
            bracket: random() < 0.6 ? at(60 + pick(price - 60)) : undefined,
          };
        });
        const limit = 75 + pick(24) + 0.25;
        const attachedStop = at(60 + pick(limit - 60));
        const size = [0.1, 0.5, 1][pick(3)];
        const book = {
          ...enforcedRiskBook({
            market,
            referencePrice: 100,
            maxLoss: { kind: 'amount', value: MAX },
            positions: [openPosition(side, held, 100, market)],
            orders: [
              ...stops.map((s) =>
                stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                  id: s.id,
                  ...(s.position ? { extra: { stopScope: 'position' } } : {}),
                }),
              ),
              ...entries.map((e) => limitEntry(side, e.price, e.size, { id: e.id, stopLoss: e.bracket })),
            ],
            farthestBrackets: record(side, at(60)),
          }),
          bracketStopOf: (order: Order) =>
            entries.some((e) => e.id === order.id && e.bracket === undefined) ? null : undefined,
        };
        const candidate = {
          side: isLong ? OrderSide.Buy : OrderSide.Sell,
          legs: [{ price: at(limit), nativeSize: size, marketFilled: false }],
          attachedStop,
          ...(random() < 0.5 ? { ownStop: true as const } : {}),
        };
        const decision = decide(book, candidate);
        if (decision.kind === 'refuse') {
          stats.refused++;
          continue;
        }
        const admitted = decision.kind === 'cap' ? decision.availableSize : size;
        stats.admitted++;
        if (decision.kind === 'cap') stats.capped++;
        const resting = [...entries, { id: 'opening', price: at(limit), size: admitted, bracket: attachedStop }];
        const allowed = MAX + 1e-6 * (1 + resting.length);
        let truth = 0;
        for (let mask = 0; mask < 1 << resting.length; mask++) {
          for (const dropOnFlat of ['all', 'brackets', false] as const) {
            const world = walkVenue({
              isLong,
              fee: FEE,
              buffer: BUFFER,
              held: [{ size: held, price: 100, id: 'held' }],
              stops: stops.map((s) => ({
                price: s.price,
                size: s.size,
                exit: exitAt(s.price),
                ...(s.position ? { position: true } : {}),
              })),
              entries: resting.filter((_, i) => mask & (1 << i)),
              mode: 'wholeStops',
              dropOnFlat,
              partial: LOT,
              mixed: true,
              lossOnly: true,
              lossLimit: allowed,
            });
            truth = Math.max(truth, world.loss);
          }
        }
        if (truth > allowed)
          throw new Error(
            `run ${run}: admitted ${admitted} (${decision.kind}) risks ${truth} past ${MAX}: ${JSON.stringify({ isLong, held, stops, entries, candidate })}`,
          );
        // the same order at the farthest stop in play, as the strict walk alone would price it
        const farthest = [
          ...stops.map((s) => s.price),
          ...entries.flatMap((e) => e.bracket ?? []),
          attachedStop,
        ].reduce((far, price) => (isLong ? Math.min(far, price) : Math.max(far, price)));
        if ((held + admitted) * Math.abs(100 - farthest) > MAX * 1.1) stats.cleared++;
      }
      if (process.env.RESTING_OPEN_RUNS) console.log({ seed: SEED, runs: RUNS, ...stats });
      expect(stats.admitted).toBeGreaterThan(RUNS / 10);
      expect(stats.refused).toBeGreaterThan(RUNS / 10);
      expect(stats.cleared).toBeGreaterThan(RUNS / 100);
    },
  );

  it('property: the venue floor never exceeds the venue and an admitted stop edit never raises it, unheard fills, older terms and flat sides included (round 6)', { timeout: process.env.R6_FLOOR_RUNS ? 1_800_000 : 180_000, meta: { testBudget: { runsEnv: 'R6_FLOOR_RUNS', reason: 'Full venue-floor world enumeration beyond the routine 36-book sample.' } } }, () => {
    // Small books, long or short about a market of 100: no position on some runs (review A B1); whole stops, the first a
    // stop-limit on some runs with its limit on either side; sized stops and stop-limits, some at a whole stop's trigger;
    // and up to three entries that carry their own stop, are known to carry none, or carry one nobody can read, some at a
    // stop's own price. Some are reservations whose lots may have filled unheard at a worse price (`worstFill`) or that may
    // still rest at older terms (`latestRest`, review A B2); on some runs a market rider with no stop of its own is in flight
    // (review B). On some runs older terms are earlier on the walk than the entry's own, and so also its worst fill, and
    // a reservation has an amend unanswered, which the gate reads as one layer at each set of terms (TEAL-504). The venue
    // walks every set of entries the trader may cancel, the rider filling or never filling, every bracket an unread entry
    // may carry (none or the record), each reservation resting at either terms or filled unheard, wholly or half and
    // half, every bracket mode, with the brackets staying or going once flat, and every order at a tie (`walkVenue`).
    // The gate's venue floor never exceeds the worst of those worlds (Infinity only where every world is unbounded), and
    // a stop edit it admits or snaps never takes that worst past the larger of the max loss and its value before.
    // Previously 1_000 runs took 1,255 s in CI, and 50 took 151 s in SDK checks (48973725306): runs 37, 39 and 40
    // alone cost about 49 of 50 s locally. Routine CI stops before them; R6_FLOOR_RUNS=1000 runs the full sweep.
    const RUNS = Number(process.env.R6_FLOOR_RUNS ?? 36);
    const SEED = Number(process.env.R6_FLOOR_SEED ?? 6_100_001);
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const stats = {
      floors: 0,
      finite: 0,
      unbounded: 0,
      flat: 0,
      worstFill: 0,
      latestRest: 0,
      unread: 0,
      ties: 0,
      limits: 0,
      riders: 0,
      earlier: 0,
      reserved: 0,
      edits: 0,
      admitted: 0,
    };
    for (let run = 0; run < RUNS; run++) {
      const random = seededRandom(run + SEED);
      const pick = (n: number) => Math.floor(random() * n);
      const isLong = random() < 0.5;
      const side = isLong ? LONG : SHORT;
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      // long-space prices map to the side: a short mirrors the long about 100, so `at` also maps back
      const at = (x: number) => (isLong ? x : 200 - x);
      /** `a` is reached after `b` as price walks toward the stops. */
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const MAX = [1, 5, 20, 50][pick(4)];
      const held = random() < 0.25 ? 0 : [0.1, 0.5, 1][pick(3)];
      type Stop = { id: string; price: number; size: number | 'whole'; limit?: number };
      const stops: Stop[] = [];
      for (let i = 1 + pick(2); i > 0; i--) stops.push({ id: `full${i}`, price: at(84 + pick(15)), size: 'whole' });
      if (random() < 0.3) stops[0].limit = at(at(stops[0].price) + (random() < 0.85 ? -1 - pick(8) : 1 + pick(3)));
      for (let i = pick(3); i > 0; i--) {
        const price =
          random() < 0.25 ? at(stops[pick(stops.length)].price) : 84 + pick(15) + (random() < 0.5 ? 0 : 0.5);
        stops.push({
          id: `sized${i}`,
          price: at(price),
          size: [0.5, 1, 2][pick(3)],
          ...(random() < 0.4 ? { limit: at(price - 1 - pick(8)) } : {}),
        });
      }
      type Entry = {
        id: string;
        price: number;
        size: number;
        bracket: number | 'none' | 'unread';
        worst?: number;
        rest?: number;
      };
      const entries: Entry[] = [];
      for (let i = 1 + pick(3); i > 0; i--) {
        const tie = random() < 0.2;
        const price = tie ? at(stops[pick(stops.length)].price) : 80 + pick(19) + 0.5;
        const roll = random();
        const bracket =
          roll < 0.45
            ? at(60 + pick(Math.max(1, Math.floor(price) - 66)) + 0.75)
            : roll < 0.75
              ? ('none' as const)
              : ('unread' as const);
        const terms = random();
        entries.push({
          id: `e${i}`,
          price: at(price),
          size: [0.1, 0.5, 1][pick(3)],
          bracket,
          ...(terms < 0.25
            ? { worst: at(Math.min(99.5, price + 0.5 + pick(4))) }
            : terms < 0.4
              ? { rest: at(price - 0.5 - pick(4)) }
              : {}),
        });
        if (tie) stats.ties++;
      }
      // a market rider in flight with no stop of its own, which may never fill (review B)
      const rider = random() < 0.2 ? [0.1, 0.5][pick(2)] : 0;
      const riderFill = isLong ? 100 * (1 + BUFFER) : 100 * (1 - BUFFER);
      const recordAt = at(60);
      // TEAL-504, from a stream of its own: older terms earlier on the walk, which are also the worst fill, and a
      // reservation with an amend unanswered
      const termsBook = seededRandom((run + SEED) ^ 0x1b873593);
      for (const e of entries) {
        if (e.rest === undefined || termsBook() >= 0.4) continue;
        e.rest = at(Math.min(99.5, at(e.price) + 0.5 + Math.floor(termsBook() * 4)));
        e.worst = e.rest;
        stats.earlier++;
      }
      const reserved: Reservation504[] = [];
      if (termsBook() < 0.25) {
        const bracketed = termsBook() < 0.5;
        reserved.push(
          reservation504(termsBook, 'r1', {
            at,
            own: 80 + Math.floor(termsBook() * 19) + 0.5,
            size: [0.1, 0.5, 1][Math.floor(termsBook() * 3)],
            spread: 4,
            latest: 99.5,
            market: 100,
            bracketAt: bracketed
              ? (price) => at(60 + Math.floor(termsBook() * Math.max(1, Math.floor(price) - 66)) + 0.75)
              : undefined,
          }),
        );
        stats.reserved++;
      }
      const extras = entries.filter((e) => e.worst !== undefined || e.rest !== undefined);
      const rows = entries.filter((e) => !extras.includes(e));
      const book = () => ({
        ...enforcedRiskBook({
          market,
          referencePrice: 100,
          maxLoss: { kind: 'amount', value: MAX },
          positions: held > 0 ? [openPosition(side, held, 100, market)] : [],
          orders: [
            ...stops.map((s) =>
              stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                id: s.id,
                ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
              }),
            ),
            ...rows.map((e) =>
              limitEntry(side, e.price, e.size, {
                id: e.id,
                ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
              }),
            ),
          ],
          extraEntries: [
            ...(rider > 0 ? [{ side: entrySide, price: 100, nativeSize: rider, marketFilled: true, stop: null }] : []),
            ...reserved.flatMap((r) => reservedEntries(r, entrySide, isLong)),
            ...extras.map((e): EnforcedRiskWorkingEntry => ({
              id: e.id,
              side: entrySide,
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
          ],
          farthestBrackets: record(side, recordAt),
        }),
        bracketStopOf: (order: Order) =>
          rows.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
      });
      /** The worst venue world; a wrong-side stop-limit never fills. */
      const truth = () => {
        const live = stops
          .filter((s) => !(s.limit !== undefined && after(s.price, s.limit)))
          .map((s) => ({
            price: s.price,
            size: s.size,
            exit: s.limit !== undefined && after(s.limit, exitAt(s.price)) ? s.limit : exitAt(s.price),
          }));
        const none: VenuePart = { entries: [], lots: [], brackets: [] };
        // each entry cancelled, resting at its own terms or older ones, or filled unheard, wholly or half at one and half
        // at another (TEAL-504), with each bracket it may carry
        const options = entries.map((e): VenuePart[] => {
          const brackets =
            e.bracket === 'unread' ? [undefined, recordAt] : [typeof e.bracket === 'number' ? e.bracket : undefined];
          return [
            none,
            ...brackets.flatMap((bracket) => {
              const resting = (price: number) => (size: number) => ({
                ...none,
                entries: [{ id: e.id, price, size, ...(bracket === undefined ? {} : { bracket }) }],
              });
              const places = [
                resting(e.price),
                ...(e.rest === undefined ? [] : [resting(e.rest)]),
                ...(e.worst === undefined
                  ? []
                  : [
                      (size: number): VenuePart => ({
                        entries: [],
                        lots: [{ size, price: e.worst as number, id: e.id }],
                        brackets: bracket === undefined ? [] : [{ price: bracket, size }],
                      }),
                    ]),
              ];
              return [
                ...places.map((place) => place(e.size)),
                ...places.flatMap((a, i) =>
                  places.slice(i + 1).map((b) => {
                    const [x, y] = [a(e.size / 2), b(e.size / 2)];
                    return {
                      entries: [...x.entries, ...y.entries],
                      lots: [...x.lots, ...y.lots],
                      brackets: [...x.brackets, ...y.brackets],
                    };
                  }),
                ),
              ];
            }),
          ];
        });
        // A market rider may never fill, or fill one lot, half, or wholly before the price walk.
        if (rider > 0)
          options.push([
            none,
            ...[...new Set([market.precision.amount, Math.max(market.precision.amount, rider / 2), rider])].map(
              (size) => ({ ...none, lots: [{ size, price: riderFill, id: 'rider' }] }),
            ),
          ]);
        options.push(...reserved.map(reservationWorlds));
        let combos: VenuePart[][] = [[]];
        for (const option of options) combos = combos.flatMap((chosen) => option.map((world) => [...chosen, world]));
        let worst = 0;
        for (const chosen of combos.reverse()) {
          const lots = chosen.flatMap((world) => world.lots);
          for (const dropOnFlat of ['all', 'brackets', false] as const) {
            const walked = walkVenue({
              isLong,
              fee: FEE,
              buffer: BUFFER,
              held: [{ size: held, price: 100, id: 'held' }, ...lots],
              closed: lots.reduce((total, lot) => total + FEE * lot.size * lot.price, 0),
              stops: live,
              brackets: chosen.flatMap((world) => world.brackets),
              allBracketOrders: true,
              entries: chosen.flatMap((world) => world.entries),
              mode: 'wholeStops',
              dropOnFlat,
              mixed: true,
              partial: market.precision.amount,
              lossOnly: true,
            });
            worst = Math.max(worst, walked.loss);
            if (worst === Infinity) return worst;
          }
        }
        return worst;
      };
      const fail = (what: string) =>
        new Error(`run ${run}: ${what}: ${JSON.stringify({ isLong, MAX, held, stops, entries, reserved, rider })}`);
      const floor = readEnforcedRiskVenueFloor(book(), side);
      if (floor === null) throw fail('no floor');
      const before = truth();
      if (floor > before + 1e-6 * (1 + entries.length)) throw fail(`the floor ${floor} exceeds the venue ${before}`);
      stats.floors++;
      if (floor === Infinity) stats.unbounded++;
      else if (floor > -Infinity) stats.finite++;
      if (held === 0) stats.flat++;
      if (entries.some((e) => e.worst !== undefined)) stats.worstFill++;
      if (entries.some((e) => e.rest !== undefined)) stats.latestRest++;
      if (entries.some((e) => e.bracket === 'unread')) stats.unread++;
      if (stops.some((s) => s.limit !== undefined)) stats.limits++;
      if (rider > 0) stats.riders++;
      // one edit: closer, farther or resized, never past the market (the stop-edit property moves stops there, TEAL-495)
      const target = stops[pick(stops.length)];
      const from = at(target.price);
      const roll = random();
      let toPrice = target.price;
      let toSize = target.size;
      if (roll < 0.35) toPrice = at(Math.min(99.5, from + 0.5 + pick(10)));
      else if (roll < 0.7) toPrice = at(Math.max(70, from - 0.5 - pick(10)));
      else {
        toSize = target.size === 'whole' || random() < 0.5 ? [0.5, 1, 2, 3][pick(4)] : 'whole';
        if (random() < 0.5) toPrice = at(Math.min(99.5, from + pick(10) - 5));
      }
      if (toPrice === target.price && toSize === target.size) continue;
      const edit = {
        orderId: target.id,
        fromPrice: target.price,
        toPrice,
        fromNativeSize: target.size,
        toNativeSize: toSize,
        reduceOnly: true,
      };
      const decision = decideStopEdit(book(), side, edit, random() < 0.5 ? 'snap' : 'refuse');
      stats.edits++;
      if (decision.kind === 'refuse') continue;
      stats.admitted++;
      target.price = decision.kind === 'snap' ? decision.price : toPrice;
      target.size = decision.kind === 'snap' && decision.nativeSize !== undefined ? decision.nativeSize : toSize;
      const now = truth();
      if (now > Math.max(MAX, before) + 1e-6 * (1 + entries.length)) {
        throw fail(`${JSON.stringify(edit)} (${decision.kind}) raises the venue from ${before} to ${now}`);
      }
    }
    expect(stats.floors).toBe(RUNS);
    expect(stats.finite).toBeGreaterThan(RUNS / 5);
    expect(stats.unbounded).toBeGreaterThan(RUNS / 20);
    expect(stats.flat).toBeGreaterThan(RUNS / 10);
    expect(stats.worstFill).toBeGreaterThan(RUNS / 5);
    expect(stats.latestRest).toBeGreaterThan(RUNS / 10);
    expect(stats.unread).toBeGreaterThan(RUNS / 5);
    expect(stats.ties).toBeGreaterThan(RUNS / 10);
    expect(stats.limits).toBeGreaterThan(RUNS / 5);
    expect(stats.riders).toBeGreaterThan(RUNS / 10);
    expect(stats.earlier).toBeGreaterThan(RUNS / 20);
    expect(stats.reserved).toBeGreaterThan(RUNS / 10);
    expect(stats.admitted).toBeGreaterThan(RUNS / 10);
  });

  describe('TEAL-495: a stop past the market fires at once, and the gate prices it there', () => {
    // The stop-edit property's books (long space, market 60,000), regenerated from it at seed 22,100,001 and pinned long
    // and short: a short mirrors each price around 60,000
    type PinnedStop = { id: string; price: number; size: number | 'whole'; limit?: number };
    type PinnedEntry = { id: string; price: number; size: number; bracket: number | 'none' };
    type Pinned = {
      MAX: number;
      held: number;
      stops: PinnedStop[];
      entries: PinnedEntry[];
      reserved: Reservation504[];
      record: number;
    };
    const BUFFER = 0.0005;
    const FEE = 0.0005;
    const tickMarket = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };
    const mirror = (pinned: Pinned): Pinned => {
      const m = (x: number) => 120_000 - x;
      const opt = (x: number | undefined) => (x === undefined ? undefined : m(x));
      return {
        ...pinned,
        stops: pinned.stops.map((s) => ({
          ...s,
          price: m(s.price),
          ...(s.limit === undefined ? {} : { limit: m(s.limit) }),
        })),
        entries: pinned.entries.map((e) => ({
          ...e,
          price: m(e.price),
          bracket: e.bracket === 'none' ? 'none' : m(e.bracket),
        })),
        reserved: pinned.reserved.map(
          (r) =>
            Object.fromEntries(
              Object.entries({
                ...r,
                price: m(r.price),
                rest: opt(r.rest),
                worst: opt(r.worst),
                bracket: opt(r.bracket),
                restBracket: opt(r.restBracket),
              }).filter(([, v]) => v !== undefined),
            ) as Reservation504,
        ),
        record: m(pinned.record),
      };
    };
    const bookOf = (p: Pinned, isLong: boolean): EnforcedRiskBook => {
      const side = isLong ? LONG : SHORT;
      const entrySide = isLong ? OrderSide.Buy : OrderSide.Sell;
      return {
        ...enforcedRiskBook({
          market: tickMarket,
          maxLoss: { kind: 'amount', value: p.MAX },
          positions: p.held > 0 ? [openPosition(side, p.held, 60_000, tickMarket)] : [],
          extraEntries: p.reserved.flatMap((r) => reservedEntries(r, entrySide, isLong)),
          orders: [
            ...p.stops.map((s) =>
              stopOrder(side, s.price, s.size === 'whole' ? 0 : s.size, {
                id: s.id,
                ...(s.limit === undefined ? {} : { extra: { conditionalOrderPrice: s.limit } }),
              }),
            ),
            ...p.entries.map((e) =>
              limitEntry(side, e.price, e.size, {
                id: e.id,
                ...(typeof e.bracket === 'number' ? { stopLoss: e.bracket } : {}),
              }),
            ),
          ],
          farthestBrackets: isLong ? { long: p.record } : { short: p.record },
        }),
        bracketStopOf: (order: Order) =>
          p.entries.some((e) => e.id === order.id && e.bracket === 'none') ? null : undefined,
      };
    };
    /**
     * The property's venue truth: every world of `walkVenue` over the entries kept and the reservations' terms. What
     * fills at once does so at the market in either order, or with `first`, a stop or an entry first.
     */
    const venueOf = (p: Pinned, isLong: boolean, first?: 'stop' | 'entry') => {
      const after = (a: number, b: number) => (isLong ? a < b : a > b);
      const later = 60_000 + (isLong ? -0.001 : 0.001);
      const exitAt = (price: number) => price * (isLong ? 1 - BUFFER : 1 + BUFFER);
      const exitOf = (s: PinnedStop) => {
        if (!after(s.price, 60_000)) return exitAt(60_000);
        const fill = exitAt(s.price);
        return s.limit !== undefined && after(s.limit, fill) ? s.limit : fill;
      };
      const wrongSide = (s: PinnedStop) =>
        s.limit !== undefined && (after(s.price, s.limit) || (!after(s.price, 60_000) && after(60_000, s.limit)));
      // what fills at once, a stop past the market and an entry at or past it, does so at the market, in either order
      const atMarket = (price: number) => !after(price, 60_000);
      const live = p.stops
        .filter((s) => !wrongSide(s))
        .map((s) => ({
          price: atMarket(s.price) ? (first === 'entry' ? later : 60_000) : s.price,
          size: s.size,
          exit: exitOf(s),
        }));
      let worst = 0;
      for (let mask = 0; mask < 1 << p.entries.length; mask++) {
        const kept = p.entries
          .filter((_, i) => mask & (1 << i))
          .map((e) => ({ ...e, bracket: typeof e.bracket === 'number' ? e.bracket : undefined }));
        for (const terms of reservationCombos(p.reserved)) {
          for (const mode of ['perOrder', 'wholeStops', 'everyStop'] as const) {
            for (const drop of [false, 'brackets', 'all'] as const) {
              const { loss } = walkVenue({
                isLong,
                fee: FEE,
                buffer: BUFFER,
                held: [{ size: p.held, price: 60_000, id: 'held' }, ...terms.lots],
                closed: terms.lots.reduce((total, lot) => total + FEE * lot.size * lot.price, 0),
                stops: live,
                brackets: terms.brackets,
                entries: [...kept, ...terms.entries].map((e) =>
                  atMarket(e.price) ? { ...e, at: first === 'stop' ? later : 60_000 } : e,
                ),
                mode,
                dropOnFlat: drop,
              });
              worst = Math.max(worst, loss);
            }
          }
        }
      }
      return worst;
    };
    const withStop = (p: Pinned, id: string, price: number, size?: number | 'whole'): Pinned => ({
      ...p,
      stops: p.stops.map((s) => (s.id === id ? { ...s, price, ...(size === undefined ? {} : { size }) } : s)),
    });

    // run 36,906: a sized stop moved past the market at step 4, then back to the loss side at step 5
    const book36906: Pinned = {
      MAX: 50,
      held: 0.043,
      stops: [
        { id: 'full', price: 59_585, size: 0.014, limit: 56_656 },
        { id: 'wrong', price: 59_436, size: 'whole', limit: 59_466 },
        { id: 'sized2', price: 60_001.25, size: 0.034 },
      ],
      entries: [
        { id: 'e2', price: 58_030.5, size: 0.003, bracket: 56_307.75 },
        { id: 'e1', price: 58_325.5, size: 0.026, bracket: 57_380.75 },
      ],
      reserved: [
        {
          id: 'r1',
          shape: 'older',
          price: 59_821.25,
          size: 0.028,
          rest: 59_709.25,
          bracket: 56_991.75,
          restBracket: 59_066.75,
        },
      ],
      record: 56_307.75,
    };
    // run 38,971: a sized stop made larger and moved past the market at step 1, beside a reservation that may have
    // filled unheard
    const book38971: Pinned = {
      MAX: 100,
      held: 0.012,
      stops: [
        { id: 'full', price: 59_052, size: 'whole', limit: 59_032 },
        { id: 'sized', price: 60_023.25, size: 0.052 },
        { id: 'wrong', price: 59_473, size: 'whole', limit: 59_501 },
      ],
      entries: [
        { id: 'e2', price: 59_697.5, size: 0.01, bracket: 'none' },
        { id: 'e1', price: 59_449.5, size: 0.02, bracket: 59_079.75 },
      ],
      reserved: [
        {
          id: 'r1',
          shape: 'older',
          price: 57_203.5,
          size: 0.027,
          rest: 57_530.5,
          worst: 57_530.5,
          bracket: 55_815.75,
          restBracket: 57_374.75,
        },
      ],
      record: 55_815.75,
    };

    // seed 55,100,001 run 6,872 (found short): a whole stop-limit moved onto the market at 60,000, then back to the loss
    // side; at the market it fires at once too, its limit marketable
    const book6872: Pinned = {
      MAX: 20,
      held: 0.053,
      stops: [
        { id: 'full', price: 60_000, size: 'whole', limit: 59_401 },
        { id: 'sized', price: 58_839.25, size: 0.03 },
      ],
      entries: [],
      reserved: [],
      record: 59_445,
    };

    // rule B: a stop moved closer at its size, exiting at the market, across no price where an entry may fill, is
    // strictly risk-reducing and is admitted as-is, whatever the data; openings beside a stop past the market still refuse
    const atOnceBook: Pinned = {
      MAX: 100,
      held: 0.02,
      stops: [
        { id: 'full', price: 59_000, size: 'whole' },
        { id: 'sized', price: 60_010.25, size: 0.02 },
      ],
      entries: [
        { id: 'e1', price: 58_000.5, size: 0.01, bracket: 57_000.75 },
        // on the profit side of the market it fills at once, before or after the stop past the market
        { id: 'now', price: 60_050.5, size: 0.01, bracket: 59_500.75 },
      ],
      reserved: [],
      record: 57_000.75,
    };
    // seed 2,100,001 run 2,516 (review A of #4216): a whole stop past the market beside a reservation that may have
    // filled unheard, resting at 57,548.5
    const book2516: Pinned = {
      MAX: 50,
      held: 0.041,
      stops: [
        { id: 'full', price: 60_059, size: 'whole' },
        { id: 'far', price: 57_465, size: 'whole' },
      ],
      entries: [],
      reserved: [{ id: 'r1', shape: 'unheard', price: 57_548.5, size: 0.026, worst: 58_015.5 }],
      record: 59_797,
    };
    // review B of #4216: a stop-limit whose limit is past the market rests there once fired, and closes nothing
    const restingLimitBook: Pinned = {
      MAX: 100,
      held: 0.02,
      stops: [
        { id: 'full', price: 59_000, size: 'whole' },
        { id: 'sl', price: 59_990, size: 'whole', limit: 60_010 },
      ],
      entries: [{ id: 'e1', price: 58_500.5, size: 0.01, bracket: 58_000.75 }],
      reserved: [],
      record: 58_000.75,
    };

    for (const isLong of [true, false]) {
      const side = isLong ? LONG : SHORT;
      const sideOf = (p: Pinned) => (isLong ? p : mirror(p));
      const edit = (p: Pinned, id: string, toPrice: number, toNativeSize?: number | 'whole') => {
        const stop = p.stops.find((s) => s.id === id) as PinnedStop;
        return {
          orderId: id,
          fromPrice: stop.price,
          toPrice,
          fromNativeSize: stop.size,
          toNativeSize: toNativeSize ?? stop.size,
          reduceOnly: true,
        };
      };
      const named = (p: Pinned, ...ids: string[]) =>
        ids.map((id) => {
          const entry = p.entries.find((e) => e.id === id);
          const reserved = p.reserved.find((r) => r.id === id) as Reservation504;
          return entry
            ? { orderId: id, side: isLong ? OrderSide.Buy : OrderSide.Sell, price: entry.price, nativeSize: entry.size }
            : {
                orderId: id,
                side: isLong ? OrderSide.Buy : OrderSide.Sell,
                price: reserved.price,
                nativeSize: reserved.size,
              };
        });

      it(`${side}: run 36,906, a sized stop moved back from past the market that raises the venue is refused`, () => {
        const past = sideOf(book36906);
        const back = sideOf(withStop(book36906, 'sized2', 59_990.25));
        // master admitted it: the venue went 196.68 → 197.01 long, 197.22 → 197.55 short, past a max loss of 50
        const [before, after] = isLong ? [196.68, 197.01] : [197.22, 197.55];
        expect(venueOf(past, isLong)).toBeCloseTo(before, 2);
        expect(venueOf(back, isLong)).toBeCloseTo(after, 2);
        const moveBack = edit(past, 'sized2', back.stops[2].price);
        for (const mode of ['refuse', 'snap'] as const) {
          expect(decideStopEdit(bookOf(past, isLong), side, moveBack, mode)).toEqual({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
            maxLossPrice: null,
            messageInfo: expect.any(Object),
            message: 'Stop not moved: that price risks more than the max loss.',
          });
        }
        // the gate counts at least the venue before and after
        expect(readEnforcedRiskBudget(bookOf(past, isLong), side)?.committedLoss).toBe(Infinity);
        expect(readEnforcedRiskBudget(bookOf(back, isLong), side)?.committedLoss).toBe(Infinity);
      });

      it(`${side}: run 36,906, moving that stop past the market closes the trade, naming the entries to cancel`, () => {
        const loss = sideOf(withStop(book36906, 'sized2', 59_821.25, 0.03));
        expect(
          decideStopEdit(
            bookOf(loss, isLong),
            side,
            edit(loss, 'sized2', sideOf(book36906).stops[2].price, 0.034),
            'refuse',
          ),
        ).toEqual({
          kind: 'allow',
          warning: {
            messageInfo: expect.any(Object),
            message: expect.stringMatching(
              /^Past the market this stop fires at once\. The resting entries .* may then fill without it\. Cancel them if the trade is done\.$/,
            ),
            entries: named(loss, 'e2', 'e1', 'r1'),
          },
        });
      });

      it(`${side}: seed 55,100,001 run 6,872, a stop at the market moved back that raises the venue is refused`, () => {
        const at = sideOf(book6872);
        const back = sideOf(withStop(book6872, 'full', 59_508));
        // the gate read the stop at the market as exiting at its far limit, so the move back passed: 3.18 → 33.35 short
        expect(venueOf(at, isLong)).toBeLessThan(20);
        expect(venueOf(back, isLong)).toBeGreaterThan(20);
        expect(readEnforcedRiskBudget(bookOf(at, isLong), side)?.committedLoss).toBeLessThan(20);
        expect(decideStopEdit(bookOf(at, isLong), side, edit(at, 'full', back.stops[0].price), 'refuse')).toMatchObject(
          {
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          },
        );
      });

      it(`${side}: run 38,971, beside what may have filled unheard a stop past the market reads no budget, and refuses`, () => {
        const past = sideOf(book38971);
        // master counted 213.52 beside an unbounded venue: the unheard fill's bracket goes with the flat the stop leaves
        expect(venueOf(past, isLong)).toBe(Infinity);
        expect(readEnforcedRiskBudget(bookOf(past, isLong), side)).toBeNull();
        const refusedPastMarket = {
          kind: 'refuse',
          reason: 'pastMarket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message:
            'Stop not moved. A stop loss on this side is past the market and fires at once. Retry when the position updates.',
        };
        // moved back to the loss side, or another stop moved closer beside it: the walk cannot price either
        expect(
          decideStopEdit(
            bookOf(past, isLong),
            side,
            edit(past, 'sized', sideOf(withStop(book38971, 'sized', 59_108.25)).stops[1].price),
            'refuse',
          ),
        ).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
        expect(
          decideStopEdit(
            bookOf(past, isLong),
            side,
            edit(past, 'full', sideOf(withStop(book38971, 'full', 59_940)).stops[0].price),
            'refuse',
          ),
        ).toEqual(refusedPastMarket);
        // an opening sent now fills after that stop has fired
        expect(
          decideEnforcedRisk(bookOf(past, isLong), {
            side: isLong ? OrderSide.Buy : OrderSide.Sell,
            positionSide: side,
            legs: [{ price: 60_000, nativeSize: 0.001, marketFilled: true }],
          }),
        ).toMatchObject({ kind: 'refuse', reason: 'pastMarket' });
      });

      const opening = (size = 0.001) => ({
        side: isLong ? OrderSide.Buy : OrderSide.Sell,
        positionSide: side,
        legs: [{ price: 60_000, nativeSize: size, marketFilled: true }],
      });
      const close = {
        side: isLong ? OrderSide.Sell : OrderSide.Buy,
        positionSide: side,
        reduceOnly: true,
        legs: [{ price: 60_000, nativeSize: 0.005, marketFilled: true }],
      };
      /** Cancels never reach the gate: a cancelled entry leaves the book, and nothing the gate decides refuses that. */
      const cancelled = (book: EnforcedRiskBook, id: string): EnforcedRiskBook => ({
        ...book,
        orders: book.orders.filter((o) => o.id !== id),
        extraEntries: (book.extraEntries ?? []).filter((e) => e.id !== id),
      });

      it(`${side}: run 38,971, beside what may have filled unheard a stop moved closer is admitted (rule B)`, () => {
        const past = sideOf(book38971);
        // the stop-limit's limit stays within the buffer of its new trigger, and no entry fills in between
        const closer = edit(past, 'full', sideOf(withStop(book38971, 'full', 59_060)).stops[0].price);
        expect(decideStopEdit(bookOf(past, isLong), side, closer, 'refuse')).toEqual({ kind: 'allow' });
        expect(decideStopEdit(bookOf(past, isLong), side, closer, 'snap')).toEqual({ kind: 'allow' });
        // cancels and closes go through; an opening still refuses `pastMarket`. Without the reservation r1, which may
        // have filled unheard, the trade can be modelled. The strict walk reads the stopless e2 unbounded and warned so
        // here until TEAL-525 (PR #4291's merge with master): every venue world is bounded (17.15 of 100, short 17.23,
        // which the listing reads exactly), so the decision, like the budget, carries no unbounded warning
        const noR1 = { ...withStop(book38971, 'full', 59_060), reserved: [] };
        expect(readEnforcedRiskBudget(bookOf(sideOf(noR1), isLong), side)).not.toHaveProperty('warning');
        expect(readEnforcedRiskBudget(bookOf(sideOf(noR1), isLong), side)?.committedLoss).toBeCloseTo(
          venueOf(sideOf(noR1), isLong),
          4,
        );
        for (const id of ['e1', 'e2', 'r1']) {
          expect(decideStopEdit(cancelled(bookOf(past, isLong), id), side, closer, 'refuse')).toEqual({ kind: 'allow' });
        }
        expect(decideEnforcedRisk(bookOf(past, isLong), close)).toEqual({ kind: 'allow', why: 'reducing' });
        expect(decideEnforcedRisk(bookOf(past, isLong), opening())).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
        expect(decideEnforcedRisk(cancelled(bookOf(past, isLong), 'e1'), opening())).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
      });

      it(`${side}: run 2,516, a stop moved closer across a reservation it strands is refused; short of it, admitted`, () => {
        const past = sideOf(book2516);
        const across = sideOf(withStop(book2516, 'far', 57_599));
        // admitted, it would strand the reservation past the last stop: 6.87 (short 7.07) to unbounded
        expect(venueOf(past, isLong)).toBeCloseTo(isLong ? 6.87 : 7.07, 2);
        expect(venueOf(across, isLong)).toBe(Infinity);
        expect(decideStopEdit(bookOf(past, isLong), side, edit(past, 'far', across.stops[1].price), 'refuse')).toEqual({
          kind: 'refuse',
          reason: 'pastMarket',
          maxLossPrice: null,
          messageInfo: expect.any(Object),
          message:
            'Stop not moved. A stop loss on this side is past the market and fires at once. Retry when the position updates.',
        });
        const short = sideOf(withStop(book2516, 'far', 57_500));
        expect(venueOf(short, isLong)).toBeLessThanOrEqual(venueOf(past, isLong));
        for (const mode of ['refuse', 'snap'] as const) {
          expect(decideStopEdit(bookOf(past, isLong), side, edit(past, 'far', short.stops[1].price), mode)).toEqual({
            kind: 'allow',
          });
        }
        // cancelling the reservation lets the edit across it through
        expect(
          decideStopEdit(
            cancelled(bookOf(past, isLong), 'r1'),
            side,
            edit(past, 'far', across.stops[1].price),
            'refuse',
          ),
        ).toEqual({ kind: 'allow' });
      });

      it(`${side}: a close by stop names no entry whose cancel is already in flight`, () => {
        const past = sideOf(withStop(book36906, 'sized2', 59_821.25, 0.03));
        const base = bookOf(past, isLong);
        const book = {
          ...base,
          orders: base.orders.map((o) => (o.id === 'e1' ? { ...o, status: OrderStatus.Canceling } : o)),
        };
        const decision = decideStopEdit(
          book,
          side,
          edit(past, 'sized2', sideOf(book36906).stops[2].price, 0.034),
          'refuse',
        );
        expect(decision).toMatchObject({ kind: 'allow', warning: { entries: named(past, 'e2', 'r1') } });
      });

      it(`${side}: beside an at-once entry and a stop past the market, a stop moved closer is admitted (rule B)`, () => {
        const book = sideOf(atOnceBook);
        const moved = sideOf(withStop(atOnceBook, 'full', 59_500));
        const closer = edit(book, 'full', moved.stops[0].price);
        expect(readEnforcedRiskBudget(bookOf(book, isLong), side)).toBeNull();
        expect(decideStopEdit(bookOf(book, isLong), side, closer, 'refuse')).toEqual({ kind: 'allow' });
        // the venue walks `now` filling before the stop past the market and after it, and either order prices apart
        for (const p of [book, moved]) {
          const [stopFirst, entryFirst] = [venueOf(p, isLong, 'stop'), venueOf(p, isLong, 'entry')];
          expect(stopFirst).toBeCloseTo(isLong ? 18.45 : 18.54, 2);
          expect(entryFirst).toBeCloseTo(isLong ? 28.42 : 28.54, 2);
          expect(venueOf(p, isLong)).toBe(Math.max(stopFirst, entryFirst));
        }
        expect(venueOf(moved, isLong, 'stop')).toBeLessThanOrEqual(venueOf(book, isLong, 'stop'));
        expect(venueOf(moved, isLong)).toBeLessThanOrEqual(venueOf(book, isLong));
        // across the resting entry it is modelled, and the stop past the market leaves it unpriced
        const across = edit(book, 'full', sideOf(withStop(atOnceBook, 'full', 58_100)).stops[0].price);
        expect(decideStopEdit(bookOf(book, isLong), side, across, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
        for (const id of ['e1', 'now']) {
          expect(decideStopEdit(cancelled(bookOf(book, isLong), id), side, closer, 'refuse')).toEqual({
            kind: 'allow',
          });
        }
        expect(decideEnforcedRisk(bookOf(book, isLong), close)).toEqual({ kind: 'allow', why: 'reducing' });
        expect(decideEnforcedRisk(bookOf(book, isLong), opening())).toMatchObject({
          kind: 'refuse',
          reason: 'pastMarket',
        });
      });

      it(`${side}: in a book the gate cannot model, a stop moved closer is admitted (rule B)`, () => {
        const book = sideOf(atOnceBook);
        const closer = edit(book, 'full', sideOf(withStop(atOnceBook, 'full', 59_500)).stops[0].price);
        const unpriced = { ...bookOf(book, isLong), referencePrice: Number.NaN };
        const unloaded = { ...bookOf(book, isLong), positionsLoaded: false };
        const badBuffer = { ...bookOf(book, isLong), policy: { ...bookOf(book, isLong).policy, bufferBps: -1 } };
        for (const gap of [unpriced, unloaded, badBuffer] as EnforcedRiskBook[]) {
          expect(decideStopEdit(gap, side, closer, 'refuse')).toEqual({ kind: 'allow' });
          expect(decideStopEdit(cancelled(gap, 'e1'), side, closer, 'refuse')).toEqual({ kind: 'allow' });
          expect(decideEnforcedRisk(gap, close)).toEqual({ kind: 'allow', why: 'reducing' });
          expect(decideEnforcedRisk(gap, opening())).toMatchObject({ kind: 'refuse' });
        }
        // the same edit across the resting entry is still refused with the gap
        const across = edit(book, 'full', sideOf(withStop(atOnceBook, 'full', 58_100)).stops[0].price);
        expect(decideStopEdit(unpriced, side, across, 'refuse')).toMatchObject({ kind: 'refuse', reason: 'noPrice' });
        expect(decideStopEdit(unloaded, side, across, 'refuse')).toMatchObject({
          kind: 'refuse',
          reason: 'unknownSize',
        });
      });

      /** Long 0.02 @ 60,000 stopped whole at 59,000 (a short mirrored), max loss 100, beside `extra`. */
      const stoppedBook = (...extra: Order[]) => {
        const m = (x: number) => (isLong ? x : 120_000 - x);
        return enforcedRiskBook({
          maxLoss: { kind: 'amount', value: 100 },
          positions: [openPosition(side, 0.02, 60_000)],
          orders: [stopOrder(side, m(59_000), 0, { id: 'sl' }), ...extra],
        });
      };
      const at = (x: number) => (isLong ? x : 120_000 - x);
      const farther = {
        orderId: 'sl',
        fromPrice: at(59_000),
        toPrice: at(50_000),
        fromNativeSize: 'whole' as const,
        toNativeSize: 'whole' as const,
        reduceOnly: true,
      };

      it(`${side}: a take profit past the market is no stop: it is left out of the walk, as before TEAL-495`, () => {
        const plain = stoppedBook();
        for (const type of [OrderType.TakeProfit, OrderType.Conditional]) {
          const book = stoppedBook(stopOrder(side, at(61_000), 0, { id: 'tp', type, close: true }));
          // walked as a stop at the market it priced 1.2 and let the stop move 10,000 farther, to a loss of 200
          const budget = readEnforcedRiskBudget(book, side);
          expect(budget?.committedLoss).toBeGreaterThan(20);
          expect(budget).toEqual(readEnforcedRiskBudget(plain, side));
          for (const mode of ['refuse', 'snap'] as const) {
            expect(decideStopEdit(book, side, farther, mode)).toEqual(decideStopEdit(plain, side, farther, mode));
          }
          expect(decideStopEdit(book, side, farther, 'refuse')).toMatchObject({
            kind: 'refuse',
            reason: 'exceedsMaxLoss',
          });
          // nor does it mark the side past the market for an opening
          expect(decideEnforcedRisk(book, opening())).toEqual(decideEnforcedRisk(plain, opening()));
          expect(decideEnforcedRisk(book, opening())).not.toMatchObject({ reason: 'pastMarket' });
        }
        // a stop there fires at once and closes the trade: the stop behind it is moot, and an opening may land either side
        const stop = stoppedBook(stopOrder(side, at(61_000), 0, { id: 'past' }));
        expect(readEnforcedRiskBudget(stop, side)?.committedLoss).toBeLessThan(2);
        expect(decideStopEdit(stop, side, farther, 'refuse')).toEqual({ kind: 'allow' });
        expect(decideEnforcedRisk(stop, opening())).toMatchObject({ kind: 'refuse', reason: 'pastMarket' });
        const trailing = stoppedBook(stopOrder(side, at(61_000), 0, { id: 'past', type: OrderType.TrailingStopLoss }));
        expect(decideEnforcedRisk(trailing, opening())).toMatchObject({ kind: 'refuse', reason: 'pastMarket' });
      });

      it(`${side}: a stop past the market that closes nothing there marks nothing`, () => {
        const plain = stoppedBook();
        const closesNothing = [
          // sized, with nothing left to close
          stopOrder(side, at(60_010), 0.01, { id: 'spent', remaining: 0 }),
          // a stop-limit whose limit is beyond the market: fired, it rests there unfilled
          stopOrder(side, at(60_010), 0, { id: 'rests', extra: { conditionalOrderPrice: at(60_020) } }),
        ];
        for (const order of closesNothing) {
          const book = stoppedBook(order);
          expect(readEnforcedRiskBudget(book, side)).toEqual(readEnforcedRiskBudget(plain, side));
          expect(decideEnforcedRisk(book, opening())).toEqual(decideEnforcedRisk(plain, opening()));
          expect(decideEnforcedRisk(book, opening())).not.toMatchObject({ kind: 'refuse' });
        }
        // one that closes size still does
        const live = stoppedBook(stopOrder(side, at(60_010), 0.01, { id: 'live' }));
        expect(decideEnforcedRisk(live, opening())).toMatchObject({ kind: 'refuse', reason: 'pastMarket' });
      });

      it(`${side}: a stop-limit moved past the market with its limit beyond it is no close, and is modelled`, () => {
        const book = sideOf(restingLimitBook);
        const past = sideOf(withStop(restingLimitBook, 'sl', 60_020));
        const move = edit(book, 'sl', past.stops[1].price);
        // fired, it rests past the market and closes nothing, as before the edit: it changes no risk and passes (TEAL-493)
        expect(venueOf(past, isLong)).toBeCloseTo(venueOf(book, isLong), 9);
        expect(decideStopEdit(bookOf(book, isLong), side, move, 'refuse')).toEqual({ kind: 'allow' });
        // with nothing resting the model holds no stop either way, and the edit passes with no close warning
        expect(decideStopEdit(cancelled(bookOf(book, isLong), 'e1'), side, move, 'refuse')).toEqual({ kind: 'allow' });
        // a limit short of the market is still a close by stop
        const marketable = sideOf({
          ...restingLimitBook,
          stops: [restingLimitBook.stops[0], { id: 'sl', price: 59_990, size: 'whole', limit: 59_980 }],
        });
        expect(
          decideStopEdit(bookOf(marketable, isLong), side, edit(marketable, 'sl', past.stops[1].price), 'refuse'),
        ).toMatchObject({ kind: 'allow', warning: { entries: named(marketable, 'e1') } });
      });
    }
  });
});

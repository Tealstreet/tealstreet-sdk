import type { EnforcedRiskUnknownBracketEntry, EnforcedRiskWorkingEntry } from './enforcedRisk';

import { OrderSide, PositionSide } from '@tealstreet/safe-cex/src/types';
import { type EnforcedRiskBook, decideEnforcedRisk, decideStopEdit } from './enforcedRisk';
import { LINEAR_BTCUSDT } from './enforcedRisk.fixtures';
import { restingSendId, type EnforcedRiskReservations, type NewReservation } from './enforcedRiskReservations';

export const LONG = PositionSide.Long;

export const SHORT = PositionSide.Short;

/**
 * The exact warning naming resting entries that leave the trade unbounded (TEAL-551): a cancel, and an entry's stop
 * only where the gate admits that add (`addStopAt`, a lone entry here).
 */
export const unboundedWarning = (entries: readonly EnforcedRiskUnknownBracketEntry[]) => {
  const named = entries.map(({ side, nativeSize, price }) => `${side} ${nativeSize} at ${price}`);
  const listed = named.length === 1 ? named[0] : `${named.slice(0, -1).join(', ')} and ${named[named.length - 1]}`;
  const one = entries.length === 1;
  const add = one && entries[0].addStopAt !== undefined ? `, or add a stop loss at ${entries[0].addStopAt}` : '';
  return {
    message: `The trade is still unbounded. The resting ${one ? 'entry' : 'entries'} ${listed} may fill without a stop loss. To protect the trade, cancel ${one ? 'it' : 'them'}${add}.`,
    messageInfo: { kind: 'unboundedTrade', params: { entries } },
    entries,
  };
};

export const decide = (...args: Parameters<typeof decideEnforcedRisk>) => decideEnforcedRisk(...args);

/** A stop edit from the price `book` holds for the stop: the fixtures hold the pre-edit price. */
export const editStop = (
  book: EnforcedRiskBook,
  side: PositionSide,
  orderId: string,
  toPrice: number,
  mode: 'snap' | 'refuse',
) =>
  decideStopEdit(
    book,
    side,
    { orderId, fromPrice: book.orders.find((o) => o.id === orderId)?.price ?? NaN, toPrice },
    mode,
  );

/** mulberry32: a small seeded generator, so a failing run is reproducible by its number. */
export const seededRandom = (seed: number) => () => {
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
};

export type VenueStop = {
  readonly price: number;
  readonly size: number | 'whole';
  readonly exit: number;
  bracket?: true;
  position?: true;
};

/** `at`: where it fills on the walk, where that is not its fill price (at the market, for what fills at once). */
export type VenueEntry = {
  readonly id: string;
  readonly price: number;
  readonly size: number;
  readonly bracket?: number;
  readonly at?: number;
  /** The rest of an entry filled in part: it fills wholly or not at all. */
  readonly rest?: true;
  /** The original half-fill sample when quantities are expressed in native units. */
  readonly half?: number;
  /** A venue-confirmed scope; omitted worlds still choose each bracket independently. */
  readonly scope?: 'order' | 'position';
};

export type VenueLot = { size: number; readonly price: number; readonly id: string };

/** Every order of what fills at once: the last bracket replacing the stops governs (review A of #4223, B1). */
export const orderings = <T>(items: readonly T[]): T[][] =>
  items.length <= 1
    ? [[...items]]
    : items.flatMap((item, i) =>
        orderings([...items.slice(0, i), ...items.slice(i + 1)]).map((rest) => [item, ...rest]),
      );

/**
 * The venue truth of the stop-edit and opening properties: price walks toward the stops, filling each entry (its fee
 * paid) and firing each stop it reaches, and a fired stop is gone. At one price the venue promises no order, so every
 * order of the events there is walked (round 4: a stop may fire, an entry fill and another stop fire). A filled
 * entry's bracket closes its own size (`perOrder`), replaces the whole stops (`wholeStops`) or replaces every stop
 * (`everyStop`). Once flat, position-scoped stops and brackets can go with the position (`'brackets'`), and per-order
 * brackets too (`'all'`: Bybit cancels Partial TP/SL with the position, TEAL-587); standalone stops survive, and unknown
 * scope never invents a cancellation.
 * With `partial` (a lot), an entry may also fill only one lot or half of it, the rest never filling, or filling later
 * at its price, after anything else there (TEAL-491 review: a part can leave a sized stop flattening the trade).
 * With `mixed`, each bracket independently closes its own size or replaces any subset of sized venue stops, and a Full
 * bracket may leave earlier Partial brackets working beside it (TEAL-559).
 * Returns the worst loss (Infinity where size is left open), the most any order closes, and every lot any order leaves
 * open, by id.
 */
export const walkVenueCore = (
  {
    isLong,
    fee,
    buffer,
    held,
    closed = 0,
    stops,
    brackets = [],
    entries,
    mode,
    dropOnFlat = false,
    partial,
    mixed = false,
    lossOnly = false,
    lossLimit,
    allBracketOrders = false,
    flattenAfter,
    referencePrice,
    cancellable = false,
  }: {
    isLong: boolean;
    fee: number;
    buffer: number;
    held: readonly VenueLot[];
    closed?: number;
    stops: readonly VenueStop[];
    /** Brackets in place before the walk, as a filled entry's would be (an opening's own stop). */
    brackets?: readonly { price: number; size: number; scope?: 'order' | 'position' }[];
    entries: readonly VenueEntry[];
    mode: 'perOrder' | 'wholeStops' | 'everyStop';
    dropOnFlat?: false | 'brackets' | 'all';
    partial?: number;
    mixed?: boolean;
    /** Stop once unbounded: callers asking only for worst loss do not need the remaining realized losses or IDs. */
    lossOnly?: boolean;
    /** A completed world above this bound settles a loss-only comparison; intermediate realized loss cannot. */
    lossLimit?: number;
    /** Share continuation states across every execution order of the initial brackets. */
    allBracketOrders?: boolean;
    /** One separate reduce-only close after this many fills/stops, or at any point, at the last market price. */
    flattenAfter?: number | 'any';
    referencePrice?: number;
    /** Each resting entry may be cancelled, sharing continuations with the kept-entry worlds. */
    cancellable?: boolean;
  },
  trackedId?: string,
  preserveIds = false,
  preserveRows = preserveIds,
) => {
  /** `a` is reached after `b` as price walks toward the stops. */
  const after = (a: number, b: number) => (isLong ? a < b : a > b);
  type Scope = typeof mode | ReadonlySet<VenueStop>;
  // Each bracket may replace any subset of the sized venue stops, independently of every other bracket.
  const sized = stops.filter((stop) => stop.size !== 'whole');
  const modes: Scope[] = mixed
    ? [
        ...Array.from({ length: 2 ** sized.length }, (_, index) => {
          const mask = 2 ** sized.length - 1 - index;
          return new Set(sized.filter((_, i) => mask & (1 << i)));
        }),
        'perOrder',
      ]
    : [mode];
  const modesFor = (scope: 'order' | 'position' | undefined): Scope[] =>
    scope === 'order'
      ? ['perOrder']
      : scope === 'position'
        ? modes.filter((own) => own !== 'perOrder').length > 0
          ? modes.filter((own) => own !== 'perOrder')
          : ['wholeStops']
        : modes;
  /**
   * With `mixed`, a Full bracket either replaces earlier Partial (per-order) brackets or leaves them working beside it,
   * as Bybit does (TEAL-559); only worlds with such a bracket live differ.
   */
  const placements = (live: readonly VenueStop[], own: Scope): (readonly [Scope, boolean])[] =>
    mixed && own !== 'perOrder' && own !== 'everyStop' && live.some((stop) => stop.bracket && !stop.position)
      ? [
          [own, false],
          [own, true],
        ]
      : [[own, false]];
  const bracketOn = (
    live: VenueStop[],
    price: number,
    size: number,
    own: Scope = mode,
    keepsPartials = false,
  ): VenueStop[] => {
    const bracket = { price, exit: price * (isLong ? 1 - buffer : 1 + buffer), bracket: true as const };
    if (own === 'perOrder') return [...live, { ...bracket, size }];
    const kept =
      own === 'everyStop'
        ? []
        : live.filter((stop) =>
            stop.bracket
              ? keepsPartials && !stop.position
              : stop.size !== 'whole' && (own === 'wholeStops' || !own.has(stop)),
          );
    return [...kept, { ...bracket, size: 'whole', position: true }];
  };
  let loss = 0;
  let most = 0;
  const stranded = new Set<string>();
  const lotId = (id: string) => (preserveIds ? id : id === trackedId ? 'tracked' : 'other');
  type State = {
    lots: VenueLot[];
    closed: number;
    live: VenueStop[];
    queue: readonly VenueEntry[];
    events: number;
    market: number;
    flattened: boolean;
  };
  const seen = new Map<string, number>();
  const walk = ({ lots, closed: sum, live, queue, events, market, flattened }: State): void => {
    if (
      (lossOnly && (loss === Infinity || (lossLimit !== undefined && loss > lossLimit))) ||
      (trackedId !== undefined && stranded.has('tracked'))
    )
      return;
    if (!flattened && (flattenAfter === 'any' || events === flattenAfter)) {
      const exit = market * (isLong ? 1 - buffer : 1 + buffer);
      const total = lots.reduce(
        (cost, lot) => cost + lot.size * (isLong ? lot.price - exit : exit - lot.price) + fee * lot.size * exit,
        sum,
      );
      walk({
        lots: [],
        closed: total,
        live: live.filter((stop) => !stop.position && !(stop.bracket && dropOnFlat === 'all')),
        queue,
        events: events + 1,
        market,
        flattened: true,
      });
      if (flattenAfter !== 'any') return;
    }
    if (!preserveRows)
      lots = lots.reduce<VenueLot[]>((joined, lot) => {
        const last = joined.at(-1);
        if (last?.id === lot.id && last.price === lot.price) last.size += lot.size;
        else joined.push({ ...lot });
        return joined;
      }, []);
    if (queue.length === 0 && (flattenAfter === undefined || flattenAfter === 'any' || flattened)) {
      // Without future entries, tied stops differ only in exit cost; the more costly exit consumes size first.
      const next = lots.map((lot) => ({ ...lot }));
      const cost = (stop: VenueStop) => stop.exit * (isLong ? fee - 1 : fee + 1);
      const ordered = [...live].sort((a, b) =>
        a.price === b.price ? cost(b) - cost(a) : after(a.price, b.price) ? 1 : -1,
      );
      let total = sum;
      for (const stop of ordered) {
        let left = Math.min(
          stop.size === 'whole' ? Infinity : stop.size,
          next.reduce((held, lot) => held + lot.size, 0),
        );
        total += fee * left * stop.exit;
        while (left > 1e-12 && next.length > 0) {
          const take = Math.min(next[0].size, left);
          total += take * (isLong ? next[0].price - stop.exit : stop.exit - next[0].price);
          next[0].size -= take;
          left -= take;
          if (next[0].size <= 1e-12) next.shift();
        }
      }
      const open = next.filter((lot) => lot.size > 1e-9);
      for (const lot of open) stranded.add(lot.id);
      loss = Math.max(loss, open.length > 0 ? Infinity : total);
      most = Math.max(most, total);
      return;
    }
    // Equal future states share continuations: costs keep the greater realized loss; ID reachability needs one visit.
    const key = JSON.stringify([
      lots,
      live
        .map((stop) =>
          JSON.stringify([stops.indexOf(stop), stop.price, stop.size, stop.exit, stop.bracket, stop.position]),
        )
        .sort(),
      queue.map((entry) => JSON.stringify(entry)).sort(),
      ...(flattenAfter === undefined ? [] : [flattenAfter === 'any' ? flattened : events, market]),
    ]);
    if (seen.has(key) && (trackedId !== undefined || (seen.get(key) as number) >= sum)) return;
    seen.set(key, sum);
    const reached = [...queue.map((entry) => entry.at ?? entry.price), ...live.map((stop) => stop.price)];
    if (reached.length === 0) {
      const open = lots.filter((lot) => lot.size > 1e-9);
      for (const lot of open) stranded.add(lot.id);
      loss = Math.max(loss, open.length > 0 ? Infinity : sum);
      most = Math.max(most, sum);
      return;
    }
    const price = reached.reduce((first, p) => (after(first, p) ? p : first));
    for (const entry of queue) {
      if ((entry.at ?? entry.price) !== price) continue;
      if (cancellable)
        walk({ lots, closed: sum, live, queue: queue.filter((other) => other !== entry), events, market, flattened });
      const sizes =
        partial === undefined || entry.rest || entry.size <= partial + 1e-12
          ? [entry.size]
          : [
              ...new Set([
                partial,
                entry.half ?? Math.max(partial, Math.round(entry.size / 2 / partial) * partial),
                entry.size,
              ]),
            ];
      for (const size of sizes) {
        const left = entry.size - size;
        for (const rest of left > 1e-12 ? [[], [{ ...entry, size: left, rest: true as const }]] : [[]]) {
          for (const [own, keepsPartials] of entry.bracket === undefined
            ? [[mode, false] as const]
            : modesFor(entry.scope).flatMap((own) => placements(live, own))) {
            walk({
              lots: [...lots.map((lot) => ({ ...lot })), { size, price: entry.price, id: entry.id }],
              closed: sum + fee * size * entry.price,
              live: entry.bracket === undefined ? live : bracketOn(live, entry.bracket, size, own, keepsPartials),
              queue: [...queue.filter((other) => other !== entry), ...rest],
              events: events + 1,
              market: price,
              flattened,
            });
          }
        }
      }
    }
    const fired = new Set<string>();
    for (const stop of live) {
      const key = `${stops.indexOf(stop)}:${stop.size}:${stop.exit}:${stop.bracket ?? false}:${stop.position ?? false}`;
      if (stop.price !== price || fired.has(key)) continue;
      fired.add(key);
      const next = lots.map((lot) => ({ ...lot }));
      let left = Math.min(
        stop.size === 'whole' ? Infinity : stop.size,
        next.reduce((total, lot) => total + lot.size, 0),
      );
      let total = sum + fee * left * stop.exit;
      while (left > 1e-12 && next.length > 0) {
        const take = Math.min(next[0].size, left);
        total += take * (isLong ? next[0].price - stop.exit : stop.exit - next[0].price);
        next[0].size -= take;
        left -= take;
        if (next[0].size <= 1e-12) next.shift();
      }
      let rest = live.filter((other) => other !== stop);
      if (next.reduce((total, lot) => total + lot.size, 0) <= 1e-9) {
        rest = rest.filter((other) =>
          other.bracket ? !dropOnFlat || (dropOnFlat === 'brackets' && !other.position) : !other.position,
        );
      }
      walk({ lots: next, closed: total, live: rest, queue, events: events + 1, market: price, flattened });
    }
  };
  const starts = new Set<string>();
  const start = (live: VenueStop[], remaining: typeof brackets): void => {
    if (lossOnly && (loss === Infinity || (lossLimit !== undefined && loss > lossLimit))) return;
    if (remaining.length === 0) {
      const key = JSON.stringify(
        live.map((stop) => [stops.indexOf(stop), stop.price, stop.size, stop.exit, stop.bracket, stop.position]).sort(),
      );
      if (starts.has(key)) return;
      starts.add(key);
      walk({
        lots: held.filter((lot) => lot.size > 0).map((lot) => ({ ...lot, id: lotId(lot.id) })),
        closed,
        live,
        queue: entries.map((entry) => ({ ...entry, id: lotId(entry.id) })),
        events: 0,
        market: referencePrice ?? held[0]?.price ?? 0,
        flattened: false,
      });
      return;
    }
    for (const i of allBracketOrders ? remaining.map((_, i) => i) : [0]) {
      const { price, size, scope } = remaining[i];
      for (const [own, keepsPartials] of modesFor(scope).flatMap((own) => placements(live, own)))
        start(
          bracketOn(live, price, size, own, keepsPartials),
          remaining.filter((_, index) => index !== i),
        );
    }
  };
  start(
    stops.filter((stop) => !stop.position || held.some((lot) => lot.size > 1e-9)),
    brackets,
  );
  return { loss, closed: most, stranded };
};

export const walkVenueWithIds = (world: Parameters<typeof walkVenueCore>[0]) => {
  // Preserve the oracle's per-lot cutoff: combining distinct dust lots could move them above 1e-9.
  const tiny = (size: number) => size > 0 && size <= 1e-9;
  const partial = world.partial;
  const dust =
    world.held.some((lot) => tiny(lot.size)) ||
    world.entries.some((entry) => tiny(entry.size)) ||
    (partial !== undefined &&
      (tiny(partial) ||
        world.entries.some((entry) =>
          [partial, Math.max(partial, Math.round(entry.size / 2 / partial) * partial)].some(
            (part) => entry.size - part > 1e-12 && tiny(entry.size - part),
          ),
        )));
  const idsAtPrice = new Map<number, string>();
  const sharedPrice = [...world.held, ...world.entries].some(({ price, id }) => {
    const previous = idsAtPrice.get(price);
    idsAtPrice.set(price, id);
    return previous !== undefined && previous !== id;
  });
  if (dust) return walkVenueCore(world, undefined, true);
  if (!sharedPrice) return walkVenueCore(world, undefined, true, false);
  // Prices and FIFO quantities determine loss; IDs matter only when asking which order can remain open.
  const worst = walkVenueCore(world);
  const stranded = new Set<string>();
  if (worst.loss === Infinity && !world.lossOnly) {
    const ids = new Set([...world.held.map((lot) => lot.id), ...world.entries.map((entry) => entry.id)]);
    for (const id of ids) {
      if (walkVenueCore(world, id).stranded.has('tracked')) stranded.add(id);
    }
  }
  return { ...worst, stranded };
};

export const walkVenue = (world: Parameters<typeof walkVenueCore>[0]) => {
  const partial = world.partial ?? 0;
  const unit = partial / 2;
  const sizes = [
    ...world.held.map((lot) => lot.size),
    ...world.entries.map((entry) => entry.size),
    ...(world.brackets ?? []).map((bracket) => bracket.size),
    ...world.stops.flatMap((stop) => (stop.size === 'whole' ? [] : [stop.size])),
  ];
  const units = (size: number) => Math.round(size / unit);
  const integral =
    unit > 1e-9 &&
    sizes.every((size) => {
      const count = size / unit;
      return (
        (size === 0 || size > 1e-9) &&
        Number.isSafeInteger(units(size)) &&
        Math.abs(count - units(size)) <= Number.EPSILON * Math.max(1, Math.abs(count)) * 4
      );
    });
  if (!integral) return walkVenueWithIds(world);
  // Native half-lots make equivalent fill histories share exact quantity keys, without rounding arbitrary sizes.
  const result = walkVenueWithIds({
    ...world,
    partial: 2,
    closed: (world.closed ?? 0) / unit,
    lossLimit: world.lossLimit === undefined ? undefined : world.lossLimit / unit,
    held: world.held.map((lot) => ({ ...lot, size: units(lot.size) })),
    entries: world.entries.map((entry) => ({
      ...entry,
      size: units(entry.size),
      half: units(entry.half ?? Math.max(partial, Math.round(entry.size / 2 / partial) * partial)),
    })),
    brackets: world.brackets?.map((bracket) => ({ ...bracket, size: units(bracket.size) })),
    stops: world.stops.map((stop) => ({ ...stop, size: stop.size === 'whole' ? 'whole' : units(stop.size) })),
  });
  return { ...result, loss: result.loss * unit, closed: result.closed * unit };
};

export const ACCOUNT = 'main';

export const SYMBOL = 'BTCUSDT';

export const send = (sendId: string, nativeSize: number, extra: Partial<NewReservation> = {}): NewReservation => ({
  sendId,
  clientIds: [sendId],
  account: ACCOUNT,
  symbol: SYMBOL,
  side: OrderSide.Buy,
  leg: 'net',
  price: 60_000,
  nativeSize,
  marketFilled: true,
  ...extra,
});

export const restingId = (venueOrderId: string) => restingSendId(ACCOUNT, SYMBOL, venueOrderId);

export const held = (state: EnforcedRiskReservations) => state.sends.map((r) => r.sendId);

export const market = { ...LINEAR_BTCUSDT, precision: { amount: 0.001, price: 0.01 } };

export const record = (side: PositionSide, price: number) => (side === LONG ? { long: price } : { short: price });

/**
 * Takes each action a refused stop edit closer (or larger, not farther) offers, alone, and checks the gate admits the
 * edit after it (round 3b): cancelling the entries it names, the nearest price it names, or a stop past the market.
 * Returns the actions taken; it offers at least one.
 */
export const followAdvice = (
  book: EnforcedRiskBook,
  side: PositionSide,
  edit: Parameters<typeof decideStopEdit>[2],
  refusal: ReturnType<typeof decideStopEdit>,
): string[] => {
  if (refusal.kind !== 'refuse') return [];
  const admitted = (on: EnforcedRiskBook, toPrice = edit.toPrice) =>
    decideStopEdit(on, side, { ...edit, toPrice }, 'refuse').kind === 'allow';
  const fail = (why: string) => new Error(`${why}: ${refusal.message}`);
  const taken: string[] = [];
  if (/ Cancel (it|them) first\./.test(refusal.message)) {
    const named = new Set((refusal.unknownBracketEntries ?? []).map((entry) => entry.orderId));
    if (named.size === 0) throw fail('names no entry to cancel');
    const without = {
      ...book,
      orders: book.orders.filter((order) => !named.has(order.id)),
      extraEntries: (book.extraEntries ?? []).filter((entry) => entry.id === undefined || !named.has(entry.id)),
    };
    if (!admitted(without)) throw fail(`cancelling ${[...named]} is not admitted`);
    taken.push(refusal.reason === 'exceedsMaxLoss' ? 'cancelLate' : 'cancel');
  }
  const nearest = refusal.message.match(
    /The nearest stop (?:that keeps (?:it|them|every entry) covered|within the max loss) is (\d+(?:\.\d+)?)\./,
  );
  if (nearest) {
    if (!admitted(book, Number(nearest[1]))) throw fail(`${nearest[1]} is not admitted`);
    if (refusal.reason === 'exceedsMaxLoss' && refusal.maxLossPrice !== Number(nearest[1]))
      throw fail('maxLossPrice differs from the text');
    taken.push('nearest');
  }
  if (refusal.message.includes(' A stop moved past the market closes the trade and goes through.')) {
    if (!admitted(book, book.referencePrice as number)) throw fail('a stop past the market is not admitted');
    taken.push('pastMarket');
  }
  if (taken.length === 0) throw fail('offers nothing the gate admits');
  return taken;
};

/**
 * A reservation the gate reads with more than one set of terms (TEAL-504), in the side's prices: `unheard` may have
 * filled unheard at a worse price (`worst`); `older` may still rest at older terms (`rest`, with their bracket), and
 * where those are earlier on the walk they are also its worst fill; `pending` has an amend unanswered, so the gate
 * reads one layer at each set of terms. The venue holds one order of `size` at any of them.
 */
export type Reservation504 = {
  readonly id: string;
  readonly shape: 'unheard' | 'older' | 'pending';
  readonly price: number;
  readonly size: number;
  readonly bracket?: number;
  readonly worst?: number;
  readonly rest?: number;
  readonly restBracket?: number;
};

/**
 * What the gate reads for it: one entry, or one per layer while an amend is unanswered, the newer marked as the
 * other terms its order may hold (no row shows either).
 */
export const reservedEntries = (r: Reservation504, side: OrderSide, isLong: boolean): EnforcedRiskWorkingEntry[] => {
  const known = [r.bracket, r.restBracket].filter((stop): stop is number => stop !== undefined);
  const farther =
    known.length === 0 ? null : known.reduce((far, stop) => (isLong ? Math.min(far, stop) : Math.max(far, stop)));
  const bracket = { stop: farther, ...(known.length > 0 ? { knownStops: known } : {}) };
  const entry = (price: number, extra: Partial<EnforcedRiskWorkingEntry>): EnforcedRiskWorkingEntry => ({
    id: r.id,
    side,
    price,
    nativeSize: r.size,
    marketFilled: false,
    ...bracket,
    ...extra,
  });
  const worstFill = r.worst === undefined ? {} : { worstFill: { price: r.worst, marketFilled: false } };
  if (r.shape === 'pending') {
    return [entry(r.rest as number, {}), entry(r.price, { ...worstFill, alternateTerms: true })];
  }
  return [entry(r.price, { ...worstFill, ...(r.rest === undefined ? {} : { latestRest: r.rest }) })];
};

export type VenuePart = { entries: VenueEntry[]; lots: VenueLot[]; brackets: { price: number; size: number }[] };

/**
 * The venue's worlds for it: cancelled, resting wholly at its own or its older terms with their bracket, held from the
 * start at its worst fill with the older bracket, or half at one of those and half at another.
 */
export const reservationWorlds = (r: Reservation504): VenuePart[] => {
  const resting =
    (price: number, bracket: number | undefined) =>
    (size: number): VenuePart => ({
      entries: [{ id: r.id, price, size, ...(bracket === undefined ? {} : { bracket }) }],
      lots: [],
      brackets: [],
    });
  const heldBracket = r.restBracket ?? r.bracket;
  const places: ((size: number) => VenuePart)[] = [
    resting(r.price, r.bracket),
    ...(r.rest === undefined ? [] : [resting(r.rest, r.restBracket)]),
    ...(r.worst === undefined
      ? []
      : [
          (size: number): VenuePart => ({
            entries: [],
            lots: [{ id: r.id, price: r.worst as number, size }],
            brackets: heldBracket === undefined ? [] : [{ price: heldBracket, size }],
          }),
        ]),
  ];
  const join = (a: VenuePart, b: VenuePart): VenuePart => ({
    entries: [...a.entries, ...b.entries],
    lots: [...a.lots, ...b.lots],
    brackets: [...a.brackets, ...b.brackets],
  });
  return [
    { entries: [], lots: [], brackets: [] },
    ...places.map((place) => place(r.size)),
    ...places.flatMap((a, i) => places.slice(i + 1).map((b) => join(a(r.size / 2), b(r.size / 2)))),
  ];
};

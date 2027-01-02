import type { EngineEvent } from '@tealstreet/safe-cex-wasm/host';
import type { SerializedCommandError } from '../../commandOutcome';
import type { ExchangeName, OrderFillEvent, PlaceOrderOpts } from '../../types';

import { deserializeCommandError, serializeCommandError } from '../../commandOutcome';
import { OrderType } from '../../types';

// Venues that accept or refuse an order on the account stream, after their placement answer, and how
// long an unfilled one must stay accepted to count: MEXC and BloFin show a refused order as open first.
// List a venue only if its stream decides every order; see "Orders decided after…" in sdk-rs/README.md.
const DECIDES_AFTER_ANSWER: Partial<Record<ExchangeName, (orders: readonly PlaceOrderOpts[]) => number>> = {
  apexomni: () => 0,
  blofin: (orders) => (orders.some((order) => order.reduceOnly) ? 3_000 : 250),
  kucoin: () => 0,
  lighter: () => 0,
  mexc: () => 250,
  paradex: () => 0,
};

export const decidesAfterAnswer = (name: ExchangeName): boolean => name in DECIDES_AFTER_ANSWER;

// Venues a page engine (LOCAL, COSIGNED) confirms too, from the decisions its source engine relays.
// Lighter is absent because its page engine reads its own orders back.
const CONFIRMED_ON_PAGE: ReadonlySet<ExchangeName> = new Set<ExchangeName>(['paradex']);

export const confirmsOnPage = (name: ExchangeName): boolean => CONFIRMED_ON_PAGE.has(name);

/** Decisions were measured at about 0.2 s; past this the outcome is unknown. */
export const PLACEMENT_DECISION_WAIT_MS = 5_000;

/** How long a placement waits for the order stream to connect, so its decision isn't missed. */
export const ORDER_STREAM_WAIT_MS = 3_000;

const UNCONFIRMED = 'We couldn’t confirm this change. Check your open orders before trying again.';
/** The engine's own form of it, which can name the exchange's reason before the action (TEAL-1221). */
const SAYS_UNCONFIRMED = /confirm this change\b.*Check your open orders before trying again\./s;

type Refusal = { id: string; type?: string; error: SerializedCommandError };
type Decisions = { live: string[]; refused: Refusal[]; undecided: string[]; filled: ReadonlySet<string> };

/** Collects the venue's decisions. Create it before the send: a decision can beat the placement answer. */
export class PlacementWatch {
  /** When each order was first accepted. */
  private readonly accepted = new Map<string, number>();
  private readonly filled = new Set<string>();
  private readonly refused = new Map<string, Refusal>();
  private readonly holdMs: number;
  private wake?: () => void;

  constructor(
    name: ExchangeName,
    private readonly orders: readonly PlaceOrderOpts[],
  ) {
    this.holdMs = DECIDES_AFTER_ANSWER[name]?.(orders) ?? 0;
  }

  receiveEvent = ({ code, message, fields }: EngineEvent) => {
    const id = fields?.orderId;
    if (typeof id !== 'string') return;
    if (code === 'order.accepted') this.accept(id);
    else if (code === 'order.rejected') {
      // An order refused after part of it filled still took effect.
      if (fields?.filled) this.filled.add(id);
      const type = typeof fields?.orderType === 'string' ? fields.orderType : undefined;
      this.refused.set(id, { id, type, error: serializeCommandError({ ...fields, message }) });
    }
    this.wake?.();
  };

  receiveFill = ({ orderId }: OrderFillEvent) => {
    if (!orderId) return;
    this.filled.add(orderId);
    this.wake?.();
  };

  private accept = (id: string) => {
    if (!this.accepted.has(id)) this.accepted.set(id, Date.now());
  };

  private isDecided = (id: string) => this.filled.has(id) || this.refused.has(id) || this.accepted.has(id);

  /** A stop or target: part of it filling doesn't show that the rest still protects the position. */
  private isProtective = (ids: readonly string[], index: number) => {
    const [first] = this.orders;
    if (this.orders.length === 1 && index > 0) return Boolean(first.stopLoss || first.takeProfit);
    return this.orders.length === ids.length && isLeg(this.orders[index].type);
  };

  /** How long until every order is decided for good: 0 when they are, Infinity while one has no decision. */
  private remainingMs = (ids: readonly string[]) =>
    Math.max(
      0,
      ...ids.map((id, index) => {
        if (this.refused.has(id) || (this.filled.has(id) && !this.isProtective(ids, index))) return 0;
        const at = this.accepted.get(id);
        return at === undefined ? Infinity : at + this.holdMs - Date.now();
      }),
    );

  /** Resolves once every order is decided, or the wait is over. */
  settle = async (ids: readonly string[]): Promise<Decisions> => {
    await new Promise<void>((resolve) => {
      const limit = setTimeout(resolve, PLACEMENT_DECISION_WAIT_MS);
      let hold: ReturnType<typeof setTimeout> | undefined;
      this.wake = () => {
        clearTimeout(hold);
        const remaining = this.remainingMs(ids);
        if (remaining === Infinity) return;
        if (remaining > 0) {
          hold = setTimeout(() => this.wake?.(), remaining);
          return;
        }
        clearTimeout(limit);
        resolve();
      };
      this.wake();
    });
    this.wake = undefined;
    const isRefused = (id: string) =>
      this.refused.has(id) && (!this.filled.has(id) || isLeg(this.refused.get(id)?.type));
    return {
      live: ids.filter((id) => this.isDecided(id) && !isRefused(id)),
      refused: ids.flatMap((id) => (isRefused(id) ? (this.refused.get(id) ?? []) : [])),
      undecided: ids.filter((id) => !this.isDecided(id)),
      filled: this.filled,
    };
  };
}

const LEG_NAMES: Partial<Record<string, string>> = {
  [OrderType.StopLoss]: 'stop loss',
  [OrderType.TakeProfit]: 'take profit',
};
const isLeg = (type?: string) => LEG_NAMES[type ?? ''] !== undefined;
const named = (ids: readonly string[]) => `${ids.length > 1 ? 'IDs' : 'ID'} ${ids.join(', ')}`;
const sentence = (text: string) => (/[.!?]$/.test(text) ? text : `${text}.`);

/** What a bracket entry is left with when the venue took it and refused its own stop or target. */
const unprotectedEntry = (
  orders: readonly PlaceOrderOpts[],
  entry: string,
  { live, refused, filled }: Decisions,
): string | undefined => {
  if (orders.length !== 1 || !live.includes(entry) || !(orders[0].stopLoss || orders[0].takeProfit)) return undefined;
  const missing = refused.map(({ type }) => LEG_NAMES[type ?? '']);
  if (!missing.length || missing.includes(undefined)) return undefined;
  const open = orders[0].type === OrderType.Market || filled.has(entry);
  // A stop that filled in part, or an entry that closed a position, can have left none open.
  return `${open ? 'If your position is open, it' : 'Your entry order is open and'} has no ${missing.join(' or ')} from this order.`;
};

/**
 * The placement's real result as an error, or undefined when the venue took every order. `failure`
 * is the command's own error when some orders were already refused in the answer. An order that is
 * live or undecided is always named, and never leaves the outcome `rejected` or `notSent`.
 */
export const placementFailure = (
  venue: string,
  orders: readonly PlaceOrderOpts[],
  ids: readonly string[],
  decisions: Decisions,
  failure?: unknown,
): (Error & SerializedCommandError) | undefined => {
  const { live, refused, undecided } = decisions;
  if (failure === undefined && !refused.length && !undecided.length) return undefined;
  const base = failure === undefined ? undefined : serializeCommandError(failure);
  const reasons = [...(base ? [base.message] : []), ...refused.map(({ error }) => error.message)];
  const entry = unprotectedEntry(orders, ids[0], decisions);
  const partlyFilled = refused.filter(({ id }) => decisions.filled.has(id));
  const notes = [
    ...partlyFilled.map(({ type }) => `Part of the ${LEG_NAMES[type ?? '']} had already filled.`),
    ...(entry ? [entry] : []),
    ...(live.length ? [`Placed: ${named(live)}.`] : []),
    ...(undecided.length ? [`${venue} hasn’t confirmed ${named(undecided)}.`] : []),
    ...(undecided.length && !SAYS_UNCONFIRMED.test(base?.message ?? '') ? [UNCONFIRMED] : []),
  ];
  const text = [...new Set(reasons)];
  const known = [...live, ...partlyFilled.map(({ id }) => id), ...undecided];
  const {
    outcome,
    elements,
    partialOrderIds: _ids,
    partialOrderCount: _count,
    ...details
  } = base ?? refused[0]?.error ?? ({} as SerializedCommandError);
  const unknown = undecided.length > 0 || (base !== undefined && outcome === 'unknown');
  return deserializeCommandError({
    ...details,
    // The rows of a partly refused answer called these orders placed.
    ...(elements && !refused.length ? { elements } : {}),
    // A lone refusal keeps its exact words: hosts match how some of them end.
    message: text.length + notes.length === 1 ? text[0] : [...text.map(sentence), ...notes].join(' '),
    ...(unknown ? { outcome: 'unknown' } : known.length ? {} : { outcome: 'rejected' }),
    ...(known.length ? { partialOrderIds: known, partialOrderCount: known.length } : {}),
  });
};

/** How long a refusal a placement told still waits for its source's error, which is a message of its own. */
export const TOLD_REFUSAL_MS = 1_000;

type ExpectedError = { id: string; message: string; told?: ReturnType<typeof setTimeout> };

/**
 * Keeps a page from telling a refusal twice. The source engine reports it as an error too, in a
 * message after the refusal's event: before the placement ends that error is held, after it dropped.
 */
export class RefusalNotices {
  private open = 0;
  private isTelling = false;
  private expected: ExpectedError[] = [];
  private held: Array<{ id: string; show: () => void }> = [];

  begin = () => {
    this.open++;
  };

  receiveEvent = ({ code, level, message, fields }: EngineEvent) => {
    if (code !== 'order.rejected' || level !== 'error' || typeof fields?.orderId !== 'string') return;
    // A source sends each error right after its event, so an older one with these words is not coming.
    for (const old of this.expected.filter((refusal) => refusal.told && refusal.message === message)) this.forget(old);
    if (this.open) this.expected.push({ id: fields.orderId, message });
  };

  /** Runs the page's own report, which `hold` must never take for the source's. */
  tell = (report: () => void) => {
    this.isTelling = true;
    try {
      report();
    } finally {
      this.isTelling = false;
    }
  };

  /** Takes the error of a refusal just reported; false for every other error. A worker puts a prefix before it. */
  hold = (message: unknown, show: () => void): boolean => {
    if (this.isTelling || typeof message !== 'string') return false;
    const refusal = this.expected.find((expected) => message.endsWith(expected.message));
    if (!refusal) return false;
    this.forget(refusal);
    if (!refusal.told) this.held.push({ id: refusal.id, show });
    return true;
  };

  /** Ends one placement: refusals its own result told are dropped, the rest are shown. */
  end = (told: readonly string[]) => {
    this.open--;
    this.held = this.held.filter(({ id }) => !told.includes(id));
    for (const refusal of this.expected)
      if (told.includes(refusal.id)) refusal.told ??= setTimeout(() => this.forget(refusal), TOLD_REFUSAL_MS);
    if (this.open) return;
    const rest = this.held;
    this.held = [];
    this.expected = this.expected.filter((refusal) => refusal.told);
    for (const { show } of rest) show();
  };

  private forget = (refusal: ExpectedError) => {
    clearTimeout(refusal.told);
    this.expected = this.expected.filter((other) => other !== refusal);
  };
}

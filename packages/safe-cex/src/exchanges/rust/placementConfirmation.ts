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

/** Decisions were measured at about 0.2 s; past this the outcome is unknown. */
export const PLACEMENT_DECISION_WAIT_MS = 5_000;

/** How long a placement waits for the order stream to connect, so its decision isn't missed. */
export const ORDER_STREAM_WAIT_MS = 3_000;

const UNCONFIRMED = 'We couldn’t confirm this change. Check your open orders before trying again.';
/** The engine's own form of it, which can name the exchange's reason before the action (TEAL-1221). */
const SAYS_UNCONFIRMED = /confirm this change\b.*Check your open orders before trying again\./s;

type Refusal = { type?: string; error: SerializedCommandError };
type Decisions = { live: string[]; refused: Refusal[]; undecided: string[]; filled: ReadonlySet<string> };

/** Collects the venue's decisions. Create it before the send: a decision can beat the placement answer. */
export class PlacementWatch {
  /** When each order was first accepted. */
  private readonly accepted = new Map<string, number>();
  private readonly filled = new Set<string>();
  private readonly refused = new Map<string, Refusal>();
  private readonly holdMs: number;
  private wake?: () => void;

  constructor(name: ExchangeName, orders: readonly PlaceOrderOpts[]) {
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
      this.refused.set(id, { type, error: serializeCommandError({ ...fields, message }) });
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

  /** How long until every order is decided for good: 0 when they are, Infinity while one has no decision. */
  private remainingMs = (ids: readonly string[]) =>
    Math.max(
      0,
      ...ids.map((id) => {
        if (this.filled.has(id) || this.refused.has(id)) return 0;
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
    const isRefused = (id: string) => this.refused.has(id) && !this.filled.has(id);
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
  return `${open ? 'Your position is open' : 'Your entry order is open'} and has no ${missing.join(' or ')} from this order.`;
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
  const notes = [
    ...(entry ? [entry] : []),
    ...(live.length ? [`Placed: ${named(live)}.`] : []),
    ...(undecided.length ? [`${venue} hasn’t confirmed ${named(undecided)}.`] : []),
    ...(undecided.length && !SAYS_UNCONFIRMED.test(base?.message ?? '') ? [UNCONFIRMED] : []),
  ];
  const text = [...new Set(reasons)];
  const known = [...live, ...undecided];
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

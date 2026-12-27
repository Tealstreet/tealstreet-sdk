import type { EngineEvent } from '@tealstreet/safe-cex-wasm/host';
import type { SerializedCommandError } from '../../commandOutcome';
import type { ExchangeName, OrderFillEvent, PlaceOrderOpts } from '../../types';

import { deserializeCommandError, serializeCommandError } from '../../commandOutcome';
import { OrderType } from '../../types';

/**
 * Venues whose placement answer only says the request arrived: the order is accepted or refused
 * a moment later on the account stream, which their engine reports as `order.accepted` /
 * `order.rejected` with an `orderId`. List a venue only once its live stream was seen to decide
 * every order that way; elsewhere a confirmed placement would read as unknown.
 */
const DECIDES_AFTER_ANSWER: ReadonlySet<ExchangeName> = new Set<ExchangeName>(['paradex']);

export const decidesAfterAnswer = (name: ExchangeName): boolean => DECIDES_AFTER_ANSWER.has(name);

/** Decisions were measured at about 0.2 s; past this the outcome is unknown. */
export const PLACEMENT_DECISION_WAIT_MS = 5_000;

const UNCONFIRMED = 'We couldn’t confirm this change. Check your open orders before trying again.';

type Refusal = { type?: string; error: SerializedCommandError };
type Decisions = { live: string[]; refused: Refusal[]; undecided: string[]; filled: ReadonlySet<string> };

/** Collects the venue's decisions. Create it before the send: a decision can beat the placement answer. */
export class PlacementWatch {
  private readonly accepted = new Set<string>();
  private readonly filled = new Set<string>();
  private readonly refused = new Map<string, Refusal>();
  private wake?: () => void;

  receiveEvent = ({ code, message, fields }: EngineEvent) => {
    const id = fields?.orderId;
    if (typeof id !== 'string') return;
    if (code === 'order.accepted') this.accepted.add(id);
    else if (code === 'order.rejected') {
      const type = typeof fields?.orderType === 'string' ? fields.orderType : undefined;
      this.refused.set(id, { type, error: serializeCommandError({ ...fields, message }) });
    }
    this.wake?.();
  };

  receiveFill = ({ orderId }: OrderFillEvent) => {
    if (!orderId) return;
    this.filled.add(orderId);
    this.accepted.add(orderId);
    this.wake?.();
  };

  private undecided = (ids: readonly string[]) => ids.filter((id) => !this.accepted.has(id) && !this.refused.has(id));

  /** Resolves once every order is decided, or the wait is over. */
  settle = async (ids: readonly string[]): Promise<Decisions> => {
    await new Promise<void>((resolve) => {
      const timer = setTimeout(resolve, PLACEMENT_DECISION_WAIT_MS);
      this.wake = () => {
        if (this.undecided(ids).length) return;
        clearTimeout(timer);
        resolve();
      };
      this.wake();
    });
    this.wake = undefined;
    return {
      // An order refused after part of it filled still took effect.
      live: ids.filter((id) => this.accepted.has(id)),
      refused: ids.flatMap((id) => (this.accepted.has(id) ? [] : (this.refused.get(id) ?? []))),
      undecided: this.undecided(ids),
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
    ...(undecided.length && !base?.message.includes(UNCONFIRMED) ? [UNCONFIRMED] : []),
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

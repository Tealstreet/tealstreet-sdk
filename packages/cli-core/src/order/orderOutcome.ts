import type { CommandOutcome, SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';

import { deserializeCommandError, serializeCommandError } from '@tealstreet/safe-cex/src/commandOutcome';

/** The engine's `error::UNCONFIRMED_ORDER`. Hosts match this exact text, so keep it unchanged. */
const UNCONFIRMED_ORDER = 'We couldn’t confirm this order. Check Open Orders and Positions before trying again.';

type Elements = NonNullable<SerializedCommandError['elements']>;

/** Part of the failed request took effect, or is unsettled. */
const hasEffects = (error: SerializedCommandError): boolean =>
  !!error.partialOrderIds?.length ||
  !!error.partialOrderCount ||
  error.protection !== undefined ||
  !!error.elements?.some((row) => row.status !== 'notSent');

/** What one failure proves about its request: definite only when no part of it took effect or is unsettled. */
export const callOutcome = (error: SerializedCommandError): CommandOutcome =>
  hasEffects(error) ? 'unknown' : (error.outcome ?? 'unknown');

/** Proven to have done nothing, so the command may be sent again; no outcome proves nothing. */
export const provenNotSent = (error: SerializedCommandError): boolean => callOutcome(error) === 'notSent';

const CERTAINTY: readonly CommandOutcome[] = ['notSent', 'rejected', 'unknown'];

/** What writes made one after another prove together; an accepted one can no longer read `notSent`. */
export const combineOutcomes = (outcomes: readonly CommandOutcome[]): CommandOutcome =>
  CERTAINTY[Math.max(0, ...outcomes.map((outcome) => CERTAINTY.indexOf(outcome)))];

/** What one finished command or write adds to that. */
export const outcomeOf = (result: { success?: boolean; errorDetails?: SerializedCommandError }): CommandOutcome => {
  const { success, errorDetails: error } = result;
  if (success !== false && !error) return 'rejected';
  if (!error?.outcome) return 'unknown';
  return combineOutcomes([error.outcome, success !== false || hasEffects(error) ? 'rejected' : 'notSent']);
};

/** Marks an error raised before its request reached the exchange. */
export const notSent = (error: unknown): Error => Object.assign(error as Error, { outcome: 'notSent' });

const elementError = ({ partialOrderIds, totalOrderCount, failedOrderIndex, ...error }: SerializedCommandError) => ({
  ...error,
  ...(partialOrderIds && {
    partial: {
      orderIds: partialOrderIds,
      ...(totalOrderCount !== undefined && { total: totalOrderCount }),
      ...(failedOrderIndex !== undefined && { failedIndex: failedOrderIndex }),
    },
  }),
});

export type SettledOrders = {
  orderIds: string[];
  /** Order IDs a failed request still named. */
  named: string[];
  placed: number;
  refused: number;
  unconfirmed: number;
  errorDetails?: SerializedCommandError;
};

/**
 * Every request's answer as one result; `amended[index]` is the order a request moved, since an
 * accepted amend creates no order. The hosted twin is `settle` in
 * `sdk-rs/algos/exec/src/outcome.rs`; change both together.
 */
export const settleOrders = (
  results: readonly PromiseSettledResult<unknown>[],
  amended: readonly string[] = [],
): SettledOrders => {
  const orderIds: string[] = [];
  const named: string[] = [];
  const failures: { index: number; error: SerializedCommandError; outcome: CommandOutcome }[] = [];
  const elements: unknown[] = [];
  let withoutId = 0;
  results.forEach((result, index) => {
    if (result.status === 'fulfilled') {
      if (index < amended.length) {
        elements.push({ index, status: 'applied', effect: 'amend', targetOrderId: amended[index] });
        return;
      }
      const ids = Array.isArray(result.value) ? (result.value as string[]) : [];
      if (ids.length === 0) withoutId++;
      orderIds.push(...ids);
      elements.push({ index, status: 'placed', orderIds: ids });
      return;
    }
    const error = serializeCommandError(result.reason);
    const outcome = callOutcome(error);
    failures.push({ index, error, outcome });
    for (const id of error.partialOrderIds ?? []) if (!named.includes(id)) named.push(id);
    elements.push({ index, status: outcome === 'unknown' ? 'unknown' : 'notSent', error: elementError(error) });
  });

  const placed = results.length - failures.length;
  const unconfirmed = failures.filter(({ outcome }) => outcome === 'unknown').length;
  const settled = { orderIds, named, placed, refused: failures.length - unconfirmed, unconfirmed };
  if (failures.length === 0) return settled;

  // Reads as the least certain failure, never as whichever request came first.
  const worst =
    failures.find(({ outcome }) => outcome === 'unknown') ??
    failures.find(({ outcome }) => outcome === 'rejected') ??
    failures[0];
  const known = [...new Set([...orderIds, ...named])];
  const { elements: _own, ...base } = worst.error;
  return {
    ...settled,
    errorDetails: {
      ...base,
      // An accepted request was sent, so the command as a whole never reads `notSent`.
      outcome: placed > 0 && worst.outcome === 'notSent' ? 'rejected' : worst.outcome,
      totalOrderCount: results.length,
      failedOrderIndex: worst.index,
      partialOrderIds: known,
      partialOrderCount: known.length + withoutId,
      // A `placed` row must name its order, so without one the journal could not be complete.
      ...(withoutId === 0 && { elements: elements as Elements }),
    },
  };
};

const idList = (ids: readonly string[]) => (ids.length > 0 ? ` (order IDs ${ids.join(', ')})` : '');

export const swarmSummary = (
  { orderIds, named, placed, refused, unconfirmed }: SettledOrders,
  symbol: string,
  side: string,
): string => {
  if (unconfirmed > 0) {
    const counts = [
      ...(placed > 0 ? [`${placed} placed${idList(orderIds)}`] : []),
      ...(refused > 0 ? [`${refused} failed`] : []),
      `${unconfirmed} ${symbol} ${side} order(s) not confirmed`,
    ].join(', ');
    return `Swarm${placed > 0 ? ' partial' : ''}: ${counts}${idList(named)}. ${UNCONFIRMED_ORDER}`;
  }
  if (refused === 0) return `Swarm placed: ${placed} ${symbol} ${side} order(s)`;
  return placed > 0 ? `Swarm partial: ${placed} placed, ${refused} failed` : 'Swarm: all orders failed to place';
};

const LABELS = {
  place: ['Placed', 'Not placed'],
  close: ['Closing', 'Not closed'],
  bump: ['Bumped', 'Not bumped'],
} as const;

export type OrderLeg = {
  /** What the user calls it: a symbol, a position or an order ID. */
  name: string;
  /** The resting order this request moves. */
  amends?: string;
  /** Calls `sending` right before the exchange call: an earlier throw proves nothing was sent. */
  run: (sending: () => void) => Promise<unknown>;
};

export type OrderLegsResult = SettledOrders & {
  /** The first failure as it was thrown. */
  failure?: unknown;
  /** The whole command as one error. */
  error?: Error & SerializedCommandError;
};

/** Runs a command's requests in turn; one never attempted counts as not sent. Twin of `outcome.rs` `Legs`. */
export const runOrderLegs = async (
  verb: keyof typeof LABELS,
  legs: readonly OrderLeg[],
  { attemptAll, onFailure }: { attemptAll: boolean; onFailure?: (name: string, error: Error) => void },
): Promise<OrderLegsResult> => {
  const results: PromiseSettledResult<unknown>[] = [];
  let failure: unknown;
  let stopped = false;
  for (const { name, run } of legs) {
    if (stopped) {
      results.push({ status: 'rejected', reason: notSent(new Error('not attempted')) });
      continue;
    }
    let sending = false;
    try {
      const value = await run(() => {
        sending = true;
      });
      results.push({ status: 'fulfilled', value });
    } catch (thrown) {
      const reason = sending ? thrown : notSent(thrown);
      failure ??= reason;
      results.push({ status: 'rejected', reason });
      onFailure?.(name, reason as Error);
      stopped = !attemptAll;
    }
  }
  const amended = legs.flatMap(({ amends }) => (amends === undefined ? [] : [amends]));
  const settled = settleOrders(results, amended);
  if (!settled.errorDetails) return settled;
  const message = legsMessage(LABELS[verb], legs, results);
  return { ...settled, failure, error: deserializeCommandError({ ...settled.errorDetails, message }) };
};

const legsMessage = (
  [done, notDone]: (typeof LABELS)[keyof typeof LABELS],
  legs: readonly OrderLeg[],
  results: readonly PromiseSettledResult<unknown>[],
): string => {
  const accepted: string[] = [];
  const refused: string[] = [];
  const unconfirmed: string[] = [];
  results.forEach((result, index) => {
    const { name, amends } = legs[index];
    const error = result.status === 'rejected' ? serializeCommandError(result.reason) : undefined;
    const value = result.status === 'fulfilled' ? result.value : error?.partialOrderIds;
    const ids = Array.isArray(value) && (error || amends === undefined) ? value : [];
    const notes = [
      ...(ids.length > 0 ? [`order IDs ${ids.join(', ')}`] : []),
      ...(error ? [error.message.replace(/\.+$/, '')] : []),
    ].join('; ');
    const group = !error ? accepted : callOutcome(error) === 'unknown' ? unconfirmed : refused;
    group.push(notes ? `${name} (${notes})` : name);
  });
  return [
    ...(
      [
        [done, accepted],
        [notDone, refused],
        ['Not confirmed', unconfirmed],
      ] as const
    )
      .filter(([, names]) => names.length > 0)
      .map(([label, names]) => `${label}: ${names.join(', ')}.`),
    ...(unconfirmed.length > 0 ? [UNCONFIRMED_ORDER] : []),
  ].join(' ');
};

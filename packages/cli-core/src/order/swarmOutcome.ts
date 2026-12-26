import type { CommandOutcome, SerializedCommandError } from '@tealstreet/safe-cex/src/commandOutcome';

import { serializeCommandError } from '@tealstreet/safe-cex/src/commandOutcome';

/** The engine's `error::UNCONFIRMED_ORDER`. Hosts match this exact text, so keep it unchanged. */
const UNCONFIRMED_ORDER = 'We couldn’t confirm this order. Check Open Orders and Positions before trying again.';

type Elements = NonNullable<SerializedCommandError['elements']>;

/** What one failure proves about its order: definite only when no part of it took effect or is unsettled. */
export const callOutcome = (error: SerializedCommandError): CommandOutcome => {
  const effects =
    !!error.partialOrderIds?.length ||
    !!error.partialOrderCount ||
    error.protection !== undefined ||
    !!error.elements?.some((row) => row.status !== 'notSent');
  return effects ? 'unknown' : (error.outcome ?? 'unknown');
};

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

const idList = (ids: readonly string[]) => (ids.length > 0 ? ` (order IDs ${ids.join(', ')})` : '');

export type SwarmOutcome = {
  orderIds: string[];
  placed: number;
  unconfirmed: number;
  summary: string;
  errorDetails?: SerializedCommandError;
};

/**
 * Every swarm order's answer as one result. The hosted twin is `swarm::settle` in
 * `sdk-rs/algos/exec/src/swarm.rs`; change both together.
 */
export const settleSwarm = (
  results: readonly PromiseSettledResult<unknown>[],
  symbol: string,
  side: string,
): SwarmOutcome => {
  const orderIds: string[] = [];
  const named: string[] = [];
  const failures: { index: number; error: SerializedCommandError; outcome: CommandOutcome }[] = [];
  const elements: unknown[] = [];
  let withoutId = 0;
  results.forEach((result, index) => {
    if (result.status === 'fulfilled') {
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
  if (failures.length === 0) return { orderIds, placed, unconfirmed: 0, summary: `Swarm placed: ${placed} ${symbol} ${side} order(s)` };

  // Reads as the least certain failure, never as whichever order came first.
  const worst =
    failures.find(({ outcome }) => outcome === 'unknown') ??
    failures.find(({ outcome }) => outcome === 'rejected') ??
    failures[0];
  const known = [...new Set([...orderIds, ...named])];
  const { elements: _own, ...base } = worst.error;
  const errorDetails: SerializedCommandError = {
    ...base,
    // An accepted order was sent, so the swarm as a whole never reads `notSent`.
    outcome: placed > 0 && worst.outcome === 'notSent' ? 'rejected' : worst.outcome,
    totalOrderCount: results.length,
    failedOrderIndex: worst.index,
    partialOrderIds: known,
    partialOrderCount: known.length + withoutId,
    // A `placed` row must name its order, so without one the journal could not be complete.
    ...(withoutId === 0 && { elements: elements as Elements }),
  };

  const unconfirmed = failures.filter(({ outcome }) => outcome === 'unknown').length;
  const refused = failures.length - unconfirmed;
  let summary: string;
  if (unconfirmed > 0) {
    const counts = [
      ...(placed > 0 ? [`${placed} placed${idList(orderIds)}`] : []),
      ...(refused > 0 ? [`${refused} failed`] : []),
      `${unconfirmed} ${symbol} ${side} order(s) not confirmed`,
    ].join(', ');
    summary = `Swarm${placed > 0 ? ' partial' : ''}: ${counts}${idList(named)}. ${UNCONFIRMED_ORDER}`;
  } else {
    summary = placed > 0 ? `Swarm partial: ${placed} placed, ${refused} failed` : 'Swarm: all orders failed to place';
  }
  return { orderIds, placed, unconfirmed, summary, errorDetails };
};

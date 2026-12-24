import type { Position, PositionSide } from '@tealstreet/safe-cex/src/types';
import type { ExchangeLike } from '../types';

import {
  deserializeCommandError,
  serializeCommandError,
  type CommandOutcome,
  type SerializedCommandError,
} from '@tealstreet/safe-cex/src/commandOutcome';
import { formatAmount } from '@tealstreet/script-api-core/src/order/downSizeReduceOrder';

/** A full close the exchange accepted. */
export interface SentClose {
  readonly symbol: string;
  readonly side: PositionSide;
  /** Position size before the close, base units. */
  readonly before: number;
  readonly orderIds: readonly string[];
}

const CONFIRM_TIMEOUT_MS = 5_000;
const POLL_INTERVAL_MS = 100;

export const sentClose = (position: Position, orderIds: readonly string[] | undefined): SentClose => ({
  symbol: position.symbol,
  side: position.side,
  before: Math.abs(position.contracts),
  orderIds: orderIds ?? [],
});

const sizeOf = (exchange: ExchangeLike, { symbol, side }: SentClose): number =>
  (exchange.store?.positions ?? [])
    .filter((position) => position.symbol === symbol && position.side === side)
    .reduce((sum, position) => sum + Math.abs(position.contracts), 0);

/** Acceptance is not a close: waits for each position to go, and returns what is still open as one error. */
export const confirmClosed = async (
  exchange: ExchangeLike,
  closes: readonly SentClose[],
): Promise<Error | undefined> => {
  const deadline = Date.now() + CONFIRM_TIMEOUT_MS;
  while (closes.some((close) => sizeOf(exchange, close) > 0) && Date.now() < deadline) {
    await new Promise<void>((resolve) => setTimeout(resolve, POLL_INTERVAL_MS));
  }

  let outcome: CommandOutcome = 'rejected';
  const open = closes.flatMap((close) => {
    const left = sizeOf(exchange, close);
    if (left <= 0) return [];
    // No fill seen: the order may still be working, or our copy of the position may be behind.
    const unseen = left >= close.before;
    if (unseen) outcome = 'unknown';
    const precision = exchange.store?.markets?.find((m) => m.symbol === close.symbol)?.precision?.amount ?? 0;
    const size = `${formatAmount(left, precision)} of ${formatAmount(close.before, precision)} ${close.symbol} ${close.side}`;
    return [
      unseen
        ? `The close for ${close.symbol} ${close.side} was accepted, but we haven’t seen it fill. ${size} may still be open.`
        : `${size} is still open.`,
    ];
  });
  if (open.length === 0) return undefined;
  return deserializeCommandError({
    message: `${open.join(' ')} Check your positions before trying again.`,
    outcome,
    partialOrderIds: closes.flatMap(({ orderIds }) => [...orderIds]),
    partialOrderCount: closes.length,
  });
};

/** A sweep's refused legs and unfinished closes as one failure: `notSent` only when nothing was accepted or in doubt. */
export const combineCloseFailures = (
  refused: readonly SerializedCommandError[],
  stillOpen: Error | undefined,
  placed: number,
): SerializedCommandError | undefined => {
  const open = stillOpen && serializeCommandError(stillOpen);
  const failures = [...refused, ...(open ? [open] : [])];
  if (failures.length === 0) return undefined;
  const has = (outcome: CommandOutcome) => failures.some((failure) => failure.outcome === outcome);
  const partialOrderIds = failures.flatMap((failure) => failure.partialOrderIds ?? []);
  return {
    message: [
      ...(refused.length > 0 ? [`${refused.length} position(s) not closed.`] : []),
      ...(open ? [open.message] : []),
    ].join(' '),
    outcome: has('unknown') ? 'unknown' : placed > 0 || has('rejected') ? 'rejected' : 'notSent',
    ...(partialOrderIds.length > 0 && { partialOrderIds }),
    ...(placed > 0 && { partialOrderCount: Math.max(placed, partialOrderIds.length) }),
  };
};

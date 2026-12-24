import type { Position, PositionSide } from '@tealstreet/safe-cex/src/types';
import type { ExchangeLike } from '../types';

import {
  deserializeCommandError,
  serializeCommandError,
  type SerializedCommandError,
} from '@tealstreet/safe-cex/src/commandOutcome';
import { hasFreshPositionsRead, type ReadableExchange } from './enforcedRisk/ledger';
import { callOutcome } from './swarmOutcome';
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
const READ_INTERVAL_MS = 500;
/** When a fresh read still out is given up: Bitget holds one for up to 5 s after a fill. */
const READ_LIMIT_MS = 10_000;

export const sentClose = (position: Position, orderIds: readonly string[] | undefined): SentClose => ({
  symbol: position.symbol,
  side: position.side,
  before: Math.abs(position.contracts),
  orderIds: orderIds ?? [],
});

type Row = Pick<Position, 'symbol' | 'side' | 'contracts'>;

const sizeOf = (rows: readonly Row[], { symbol, side }: SentClose): number =>
  rows
    .filter((row) => row.symbol === symbol && row.side === side)
    .reduce((sum, row) => sum + Math.abs(row.contracts), 0);

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** The store as the engine has it now. It throws while an account loads, which proves nothing. */
const syncStore = (exchange: Pick<ExchangeLike, 'syncAccountState'>) => {
  try {
    exchange.syncAccountState?.();
  } catch {
    // Left as it is: only a complete list counts.
  }
};

/**
 * A complete current position list, or undefined: a resync empties the store without anything closing. As nuke's
 * `closeUntilFlat`, that is a read issued now, or the engine's own proof where the venue has no such read.
 */
const currentPositions = async (
  exchange: ReadableExchange,
  waitMs: number,
): Promise<{ open: readonly Row[]; skipped: readonly string[] } | undefined> => {
  if (!hasFreshPositionsRead(exchange)) {
    const { loaded, positions } = exchange.store ?? {};
    return loaded?.positionsComplete === true && positions ? { open: positions, skipped: [] } : undefined;
  }
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    const read = (await Promise.race([
      exchange.readPositions?.(),
      new Promise<undefined>((resolve) => {
        timer = setTimeout(() => resolve(undefined), waitMs);
      }),
    ])) as { open?: unknown; skipped?: unknown } | undefined;
    return Array.isArray(read?.open) && Array.isArray(read.skipped)
      ? { open: read.open as Row[], skipped: read.skipped as string[] }
      : undefined;
  } catch {
    return undefined; // A failed read proves nothing: the caller asks again, then says it could not confirm.
  } finally {
    clearTimeout(timer);
  }
};

/**
 * Proof that nothing in scope is open: the engine's complete list, else a read issued now. The store alone never
 * counts, since a row can drop out of a loaded list for a moment. `inScope` gets no side for a symbol a read skipped.
 */
export const noneOpen = async (
  exchange: ExchangeLike,
  inScope: (symbol: string, side?: PositionSide) => boolean,
): Promise<boolean> => {
  syncStore(exchange);
  const { loaded, positions = [] } = exchange.store ?? {};
  const current =
    loaded?.positionsComplete === true
      ? { open: positions, skipped: [] }
      : await currentPositions(exchange, READ_LIMIT_MS);
  return (
    current !== undefined &&
    !current.skipped.some((symbol) => inScope(symbol)) &&
    !current.open.some((row) => row.contracts !== 0 && inScope(row.symbol, row.side))
  );
};

/** Acceptance is not a close: waits for proof that each position is gone, and returns the rest as one error. */
export const confirmClosed = async (
  exchange: ExchangeLike,
  closes: readonly SentClose[],
): Promise<Error | undefined> => {
  const started = Date.now();
  const stored = (close: SentClose) => sizeOf(exchange.store?.positions ?? [], close);
  const proven = new Map<SentClose, number>();
  let left = closes;
  while (left.length > 0) {
    syncStore(exchange);
    const last = Date.now() - started >= CONFIRM_TIMEOUT_MS;
    // Until the store shows them gone, a read could only repeat that they are open.
    const looksClosed = left.every((close) => stored(close) === 0);
    if (looksClosed || last) {
      const current = await currentPositions(exchange, started + READ_LIMIT_MS - Date.now());
      for (const close of left)
        if (current && !current.skipped.includes(close.symbol)) proven.set(close, sizeOf(current.open, close));
        else proven.delete(close);
      left = left.filter((close) => proven.get(close) !== 0);
    }
    if (last || left.length === 0) break;
    await sleep(looksClosed ? READ_INTERVAL_MS : POLL_INTERVAL_MS);
  }
  if (left.length === 0) return undefined;

  const open = left.map((close) => {
    const name = `${close.symbol} ${close.side}`;
    const step = exchange.store?.markets?.find((m) => m.symbol === close.symbol)?.precision?.amount ?? 0;
    // What is left can be smaller than one step: never call it 0.
    const text = (amount: number) =>
      Number(formatAmount(amount, step)) > 0 ? formatAmount(amount, step) : `${amount}`;
    const size = proven.get(close);
    if (size === undefined) {
      const shown = stored(close);
      return `The close for ${name} was placed, but isn’t confirmed yet. ${shown > 0 ? text(shown) : 'It'} may still be open.`;
    }
    if (size < close.before)
      return `Your ${name} is only partly closed: ${text(size)} of ${text(close.before)} is still open.`;
    if (size > close.before)
      return `Your ${name} is still open, and larger than before: ${text(size)}, up from ${text(close.before)}.`;
    return `The close for ${name} was accepted, but we haven’t seen it fill. ${text(size)} may still be open.`;
  });
  return deserializeCommandError({
    message: `${open.join(' ')} Check your positions before trying again.`,
    // Every close here was accepted, so none may read as having had no effect.
    outcome: 'unknown',
    partialOrderIds: closes.flatMap(({ orderIds }) => [...orderIds]),
    partialOrderCount: closes.length,
  });
};

/** Refused legs and unfinished closes as one failure: `notSent` only when nothing was accepted or in doubt. */
export const combineCloseFailures = (
  refused: readonly SerializedCommandError[],
  stillOpen: Error | undefined,
  placed: number,
): SerializedCommandError | undefined => {
  const open = stillOpen && serializeCommandError(stillOpen);
  const failures = [...refused, ...(open ? [open] : [])];
  if (failures.length === 0) return undefined;
  const outcomes = failures.map(callOutcome);
  const unconfirmed = refused.filter((failure) => callOutcome(failure) === 'unknown').length;
  const partialOrderIds = failures.flatMap((failure) => failure.partialOrderIds ?? []);
  return {
    message: [
      ...(refused.length > unconfirmed ? [`${refused.length - unconfirmed} position(s) not closed.`] : []),
      ...(unconfirmed > 0 ? [`${unconfirmed} position(s) not confirmed and may still be open.`] : []),
      ...(open ? [open.message] : []),
    ].join(' '),
    outcome: outcomes.includes('unknown')
      ? 'unknown'
      : placed > 0 || outcomes.includes('rejected')
        ? 'rejected'
        : 'notSent',
    ...(partialOrderIds.length > 0 && { partialOrderIds }),
    ...(placed > 0 && { partialOrderCount: Math.max(placed, partialOrderIds.length) }),
  };
};

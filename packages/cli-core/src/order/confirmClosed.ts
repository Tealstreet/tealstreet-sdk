import type { SecondPosition } from '@tealstreet/safe-cex/src/store/secondPosition';
import type { MarginType, Position, PositionSide } from '@tealstreet/safe-cex/src/types';
import type { ExchangeLike, PositionList } from '../types';

import {
  deserializeCommandError,
  serializeCommandError,
  type SerializedCommandError,
} from '@tealstreet/safe-cex/src/commandOutcome';
import { hasFreshPositionsRead } from './enforcedRisk/ledger';
import { currentPositions, positionsComplete, READ_LIMIT_MS } from './positionProof';
import { callOutcome } from './orderOutcome';
import { formatAmount } from '@tealstreet/script-api-core/src/order/downSizeReduceOrder';

/** A full close the exchange accepted. */
export interface SentClose {
  readonly symbol: string;
  readonly side: PositionSide;
  /** Position size before the close, base units. */
  readonly before: number;
  /** Set when the exchange held a second position there: the margin mode of the one that was closed. */
  readonly marginType?: MarginType;
  readonly orderIds: readonly string[];
}

const CONFIRM_TIMEOUT_MS = 5_000;
const POLL_INTERVAL_MS = 100;
const READ_INTERVAL_MS = 500;

export const sentClose = (
  position: Position,
  orderIds: readonly string[] | undefined,
  other?: SecondPosition,
): SentClose => ({
  symbol: position.symbol,
  side: position.side,
  before: Math.abs(position.contracts),
  ...(other && { marginType: position.marginType }),
  orderIds: orderIds ?? [],
});

const sizeOf = (rows: PositionList['open'], { symbol, side }: SentClose): number =>
  rows
    .filter((row) => row.symbol === symbol && row.side === side)
    .reduce((sum, row) => sum + Math.abs(row.contracts), 0);

/** The closed position is gone and the second one there has taken its place in the list. */
const listsOther = (exchange: ExchangeLike, { symbol, side, marginType }: SentClose): boolean => {
  const rows = (exchange.store?.positions ?? []).filter((row) => row.symbol === symbol && row.side === side);
  return (
    marginType !== undefined &&
    rows.length > 0 &&
    rows.every((row) => row.marginType !== undefined && row.marginType !== marginType)
  );
};

/** One leg can be two rows, such as cross and isolated: they close as one. */
const byLeg = (sent: readonly SentClose[]): SentClose[] => {
  const legs = new Map<string, SentClose>();
  for (const close of sent) {
    const key = `${close.symbol}:${close.side}`;
    const other = legs.get(key);
    legs.set(
      key,
      other
        ? { ...other, before: other.before + close.before, orderIds: [...other.orderIds, ...close.orderIds] }
        : close,
    );
  }
  return [...legs.values()];
};

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** The store as the engine has it now. It throws while an account loads, which proves nothing. */
const syncStore = (exchange: Pick<ExchangeLike, 'syncAccountState'>) => {
  try {
    exchange.syncAccountState?.();
  } catch {
    // Left as it is: only a complete list counts.
  }
};

/** What came of the accepted closes, and the last list the exchange answered while waiting. */
export interface Confirmation {
  readonly stillOpen?: Error;
  readonly list?: PositionList;
}

/** Acceptance is not a close: waits for proof that each position is gone, and returns the rest as one error. */
export const confirmClosed = async (exchange: ExchangeLike, sent: readonly SentClose[]): Promise<Confirmation> => {
  const closes = byLeg(sent);
  const started = Date.now();
  const stored = (close: SentClose) =>
    listsOther(exchange, close) ? 0 : sizeOf(exchange.store?.positions ?? [], close);
  const proven = new Map<SentClose, number>();
  let left = closes;
  let list: PositionList | undefined;
  while (left.length > 0) {
    syncStore(exchange);
    const last = Date.now() - started >= CONFIRM_TIMEOUT_MS;
    // Until the store shows them gone, a read could only repeat that they are open.
    const looksClosed = left.every((close) => stored(close) === 0);
    if (looksClosed || last) {
      const current = await currentPositions(
        exchange,
        positionsComplete(exchange),
        started + READ_LIMIT_MS - Date.now(),
      );
      if (hasFreshPositionsRead(exchange)) list = current ?? list;
      // Every leg, also one seen flat before: closed means one read shows them all flat.
      for (const close of closes)
        if (current && !current.skipped.includes(close.symbol))
          proven.set(close, listsOther(exchange, close) ? 0 : sizeOf(current.open, close));
        else proven.delete(close);
      left = closes.filter((close) => proven.get(close) !== 0);
    }
    if (last || left.length === 0) break;
    await sleep(looksClosed ? READ_INTERVAL_MS : POLL_INTERVAL_MS);
  }
  if (left.length === 0) return { list };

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
  const stillOpen = deserializeCommandError({
    message: `${open.join(' ')} Check your positions before trying again.`,
    // Every close here was accepted, so none may read as having had no effect.
    outcome: 'unknown',
    partialOrderIds: closes.flatMap(({ orderIds }) => [...orderIds]),
    partialOrderCount: sent.length,
  });
  return { stillOpen, list };
};

/** Refused legs and unfinished closes as one failure: `notSent` only when nothing was accepted or in doubt. */
export const combineCloseFailures = (
  refused: readonly SerializedCommandError[],
  stillOpen: Error | undefined,
  { placed, orderIds }: { readonly placed: number; readonly orderIds: readonly string[] },
): SerializedCommandError | undefined => {
  const open = stillOpen && serializeCommandError(stillOpen);
  const failures = [...refused, ...(open ? [open] : [])];
  if (failures.length === 0) return undefined;
  const outcomes = failures.map(callOutcome);
  const unconfirmed = refused.filter((failure) => callOutcome(failure) === 'unknown').length;
  const partialOrderIds = [...new Set([...orderIds, ...failures.flatMap((failure) => failure.partialOrderIds ?? [])])];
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

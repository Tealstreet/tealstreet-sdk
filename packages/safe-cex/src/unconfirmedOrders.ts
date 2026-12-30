import type { UnconfirmedOrders } from '@tealstreet/safe-cex-wasm/host';

export type { UnconfirmedOrders } from '@tealstreet/safe-cex-wasm/host';

/** The engine's own words (`UNCERTAIN_AFTER_CANCEL_ALL`), for a cancel that cannot speak for such an order. */
export const UNCONFIRMED_AFTER_CANCEL_ALL =
  'An earlier order hasn’t been confirmed and may still be open. Check your open orders.';

const CANNOT_TELL: UnconfirmedOrders = { kind: 'cannotTell' };

/** An answer from an engine, a worker or a server of any age; one this build cannot read is `cannotTell`. */
export const readUnconfirmedOrders = (answer: unknown): UnconfirmedOrders => {
  const { kind, coins } = (typeof answer === 'object' && answer !== null ? answer : {}) as Record<string, unknown>;
  if (kind === 'account') return { kind };
  if (kind !== 'coins' || !Array.isArray(coins)) return CANNOT_TELL;
  const read = coins.map((coin) => {
    const { symbol, side } = (coin ?? {}) as Record<string, unknown>;
    if (typeof symbol !== 'string' || !symbol) return undefined;
    return { symbol, ...(side === 'buy' || side === 'sell' ? { side: side as 'buy' | 'sell' } : {}) };
  });
  return read.includes(undefined) ? CANNOT_TELL : { kind, coins: read.filter((coin) => coin !== undefined) };
};

/** What a cancel was about; a field left out means all of them. */
export type CancelScope = { readonly symbols?: readonly string[]; readonly side?: 'buy' | 'sell' };

/** Whether an unconfirmed order may be one `scope` is about. An order whose coin or side is not known may be. */
export const mayHoldUnconfirmedOrder = (answer: UnconfirmedOrders, { symbols, side }: CancelScope): boolean =>
  answer.kind === 'account' ||
  (answer.kind === 'coins' &&
    answer.coins.some(
      (coin) => (!symbols || symbols.includes(coin.symbol)) && (!side || coin.side === undefined || coin.side === side),
    ));

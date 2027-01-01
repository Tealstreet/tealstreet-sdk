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
  // An empty name is the engine's own for the whole account.
  if (coins.some((coin) => (coin as { symbol?: unknown } | null | undefined)?.symbol === '')) return { kind: 'account' };
  const read = coins.map((coin) => {
    const { symbol, side } = (coin ?? {}) as Record<string, unknown>;
    if (typeof symbol !== 'string') return undefined;
    return { symbol, ...(side === 'buy' || side === 'sell' ? { side: side as 'buy' | 'sell' } : {}) };
  });
  return read.includes(undefined) ? CANNOT_TELL : { kind, coins: read.filter((coin) => coin !== undefined) };
};

/**
 * Two engines' answers about one account's orders, each knowing only those it sent. A coin one of them knows beside
 * one that cannot tell is `account`: something is not confirmed, and nobody knows how much more. `cannotTell` is left
 * where neither knows of any.
 */
export const mergeUnconfirmedOrders = (a: UnconfirmedOrders, b: UnconfirmedOrders): UnconfirmedOrders => {
  if (a.kind === 'account' || b.kind === 'account') return { kind: 'account' };
  if (a.kind !== 'coins' || b.kind !== 'coins')
    return [a, b].some((answer) => answer.kind === 'coins' && answer.coins.length) ? { kind: 'account' } : CANNOT_TELL;
  const merged = new Map(a.coins.map((coin) => [coin.symbol, coin]));
  for (const coin of b.coins) {
    const known = merged.get(coin.symbol);
    merged.set(coin.symbol, !known || known.side === coin.side ? coin : { symbol: coin.symbol });
  }
  return { kind: 'coins', coins: [...merged.values()] };
};

/** What a cancel was about; a field left out means all of them. */
export type CancelScope = { readonly symbols?: readonly string[]; readonly side?: 'buy' | 'sell' };

/** Whether an unconfirmed order may be one `scope` is about. An order whose coin or side is not known may be. */
export const mayHoldUnconfirmedOrder = (answer: UnconfirmedOrders, scope: CancelScope): boolean =>
  answer.kind === 'account' || (answer.kind === 'coins' && unconfirmedCoinsIn(answer.coins, scope).length > 0);

type UnconfirmedCoin = Extract<UnconfirmedOrders, { kind: 'coins' }>['coins'][number];

/** The coins `scope` is about. */
export const unconfirmedCoinsIn = (coins: readonly UnconfirmedCoin[], { symbols, side }: CancelScope): UnconfirmedCoin[] =>
  coins.filter(
    (coin) => (!symbols || symbols.includes(coin.symbol)) && (!side || coin.side === undefined || coin.side === side),
  );

import type {
  AccountGreeks,
  OptionChainQuery,
  OptionChainRow,
  OptionChainSummary,
  OptionRight,
} from '@tealstreet/safe-cex/src/types';

/**
 * The three option reads, written once over the exchange's own methods.
 *
 * `createCoreAdapter` answers scripts and the Agent through these, and the
 * CLI's `options` command calls them directly with its session exchange, so a
 * missing method and a malformed query refuse the same way on every surface.
 * They are thin on purpose: the venue (or the base fallback, which rejects
 * naming the venue) decides whether options exist. An absent method throws
 * rather than returning `[]`, because "this account has no option chains" and
 * "this host cannot ask" are different answers.
 */
export interface OptionReadExchange {
  readonly fetchOptionChains?: () => Promise<OptionChainSummary[]>;
  readonly fetchOptionChain?: (query: OptionChainQuery) => Promise<OptionChainRow[]>;
  readonly fetchAccountGreeks?: () => Promise<AccountGreeks[]>;
}

const RIGHTS = ['call', 'put'] as const satisfies readonly OptionRight[];

const unsupported = (account: string, what: string): Error =>
  new Error(`account '${account}' does not support ${what}`);

const finiteOrUndefined = (value: unknown, key: string): number | undefined => {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== 'number' || !Number.isFinite(value)) throw new Error(`"${key}" must be a finite number`);
  return value;
};

const textOrUndefined = (value: unknown, key: string): string | undefined => {
  if (value === undefined || value === null) return undefined;
  if (typeof value !== 'string') throw new Error(`"${key}" must be a string`);
  return value.trim() === '' ? undefined : value.trim();
};

/**
 * A fresh query holding only the known fields, read ONCE from the input.
 *
 * Scripts pass arbitrary objects, so a getter could answer differently on a
 * second read; the binding passes untyped JSON. Both go through here, and the
 * venue only ever sees the copy.
 */
export const toOptionChainQuery = (input: unknown): OptionChainQuery => {
  if (input === null || typeof input !== 'object') throw new Error('option chain query must be an object');
  const source = input as Readonly<Record<string, unknown>>;
  const underlying = textOrUndefined(source.underlying, 'underlying');
  if (!underlying) throw new Error('"underlying" is required, e.g. BTC');
  const chain = textOrUndefined(source.chain, 'chain');
  const expiry = finiteOrUndefined(source.expiry, 'expiry');
  const rightValue = textOrUndefined(source.right, 'right');
  if (rightValue !== undefined && !(RIGHTS as readonly string[]).includes(rightValue)) {
    throw new Error(`"right" must be one of: ${RIGHTS.join(', ')}`);
  }
  const strikeMin = finiteOrUndefined(source.strikeMin, 'strikeMin');
  const strikeMax = finiteOrUndefined(source.strikeMax, 'strikeMax');
  if (strikeMin !== undefined && strikeMax !== undefined && strikeMin > strikeMax) {
    throw new Error('"strikeMin" must not exceed "strikeMax"');
  }
  return Object.freeze({
    underlying,
    ...(chain === undefined ? {} : { chain }),
    ...(expiry === undefined ? {} : { expiry }),
    ...(rightValue === undefined ? {} : { right: rightValue as OptionRight }),
    ...(strikeMin === undefined ? {} : { strikeMin }),
    ...(strikeMax === undefined ? {} : { strikeMax }),
  });
};

export const readOptionChains = async (
  exchange: OptionReadExchange,
  account: string,
): Promise<readonly OptionChainSummary[]> => {
  if (!exchange.fetchOptionChains) throw unsupported(account, 'option chains');
  return (await exchange.fetchOptionChains()) ?? [];
};

export const readOptionChain = async (
  exchange: OptionReadExchange,
  query: unknown,
  account: string,
): Promise<readonly OptionChainRow[]> => {
  const snapshot = toOptionChainQuery(query);
  if (!exchange.fetchOptionChain) throw unsupported(account, 'option chains');
  return (await exchange.fetchOptionChain(snapshot)) ?? [];
};

export const readAccountGreeks = async (
  exchange: OptionReadExchange,
  account: string,
): Promise<readonly AccountGreeks[]> => {
  if (!exchange.fetchAccountGreeks) throw unsupported(account, 'account greeks');
  return (await exchange.fetchAccountGreeks()) ?? [];
};

import { roundedSizesOf, withRoundedSizes } from '../roundedSizes';
import { sentSizesOf, withSentSizes } from '../sentSizes';
import type { Order, PlaceOrderOpts } from '../types';

import { ExchangeError } from '@tealstreet/safe-cex-wasm/host';
import { OrderType } from '../types';
import { uuid } from '../utils/uuid';

/**
 * How a venue honors `PlaceOrderOpts.clientOrderId`. The adapter sends the
 * caller value verbatim on exactly one native order, or rejects before any
 * write — see packages/safe-cex/CLAUDE.md → "Client order ID contract".
 */
export type ClientOrderIdRule = {
  readonly label: string;
  readonly requirement: string;
  readonly isValid: (clientOrderId: string) => boolean;
  readonly isHonorableShape?: (opts: PlaceOrderOpts) => boolean;
  /** The venue's own generated-id format, so a minted id keeps its broker attribution. */
  readonly mint?: (opts: PlaceOrderOpts) => string;
};

// Tried after a venue's own `mint`: one fits every alphanumeric rule, one every numeric rule.
export const defaultMintCandidates = (): string[] => [
  `ts${uuid()}`,
  String(100_000_000 + Math.floor(Math.random() * 900_000_000)),
];

/** Independently minted bracket children keep the caller's ASCII namespace and a fresh random suffix. */
export const inheritClientOrderIdPrefix = (
  parent: string | undefined,
  minted: string,
  prefixLength: 8 | 10,
  takeProfit: boolean,
): string => {
  const ascii = (value: string) => [...value].every((char) => char.charCodeAt(0) <= 0x7f);
  if (!parent || !ascii(parent) || !ascii(minted)) return minted;
  const keep = Math.min(prefixLength, parent.length);
  if (keep === 0) return minted;
  // A leg-specific last character differs from the parent, even if random bytes repeat.
  const suffixes = parent.endsWith('0') ? '12' : parent.endsWith('1') ? '02' : '01';
  // Filtering a native mint can remove every character; padding retains the caller namespace and venue limits.
  const padded = minted.padEnd(Math.max(minted.length, parent.length, keep + 1), '0');
  return parent.slice(0, keep) + padded.slice(keep, -1) + suffixes[takeProfit ? 1 : 0];
};

/** Bitrue carries IDs on ordinary orders, protective stops, and bracket parents. */
export const isBitrueClientOrderShape = (opts: PlaceOrderOpts): boolean =>
  opts.type === OrderType.Limit || opts.type === OrderType.Market
    ? opts.triggerPrice === undefined
    : (opts.type === OrderType.StopLoss || opts.type === OrderType.TakeProfit) &&
      (opts.triggerPrice === undefined || opts.triggerPrice === opts.price) &&
      opts.stopLoss === undefined &&
      opts.takeProfit === undefined;

export const isRegularClientOrderShape = (opts: PlaceOrderOpts): boolean =>
  (opts.type === OrderType.Limit || opts.type === OrderType.Market) &&
  opts.triggerPrice === undefined &&
  opts.stopLoss === undefined &&
  opts.takeProfit === undefined;

/** `ts` + alphanumerics, fixed length: Auto SL rewrites the prefix in place (TEAL-550). */
export const mintTsClientOrderId = (length: number): string => {
  let id = 'ts';
  while (id.length < length) id += uuid();
  return id.slice(0, length);
};

/** Plain orders plus one standalone stop-loss or take-profit, which the venue places as one conditional order. */
export const isStandaloneStopClientOrderShape = (opts: PlaceOrderOpts): boolean =>
  isRegularClientOrderShape(opts) ||
  ((opts.type === OrderType.StopLoss || opts.type === OrderType.TakeProfit) &&
    (opts.triggerPrice === undefined || opts.triggerPrice === opts.price) &&
    opts.stopLoss === undefined &&
    opts.takeProfit === undefined);

export const clientOrderIdShapeMessage = (label: string, opts: PlaceOrderOpts): string =>
  `${label} clientOrderId cannot be honored for this order shape (type=${opts.type}` +
  `${opts.stopLoss !== undefined ? ' +stopLoss' : ''}` +
  `${opts.takeProfit !== undefined ? ' +takeProfit' : ''}` +
  `${opts.triggerPrice !== undefined ? ' +triggerPrice' : ''}` +
  `${opts.close ? ' +close' : ''}` +
  '); caller client order IDs are supported only on plain Limit/Market orders';

export const clientOrderIdSplitMessage = (label: string): string =>
  `${label} clientOrderId is supported only when one order maps to one native order`;

export const patternClientOrderIdRule = (
  label: string,
  pattern: RegExp,
  overrides: Pick<ClientOrderIdRule, 'isHonorableShape' | 'mint'> = {},
): ClientOrderIdRule => ({
  label,
  requirement: `match ${pattern}`,
  isValid: (clientOrderId) => pattern.test(clientOrderId),
  ...overrides,
});

/**
 * Bitrue documents IDs under 32 characters. A filtered nanoid can come out short, so two are joined and cut to a
 * fixed 31 alphanumerics: every mint keeps `ts` and one length, which callers' own tags (NX auto stop) rely on.
 */
export const bitrueClientOrderIdRule = patternClientOrderIdRule('Bitrue', /^.{1,31}$/, {
  isHonorableShape: isBitrueClientOrderShape,
  mint: () => `ts${uuid()}${uuid()}`.slice(0, 31),
});

/** Shared with NX's hosted accounts, which have no adapter to ask. */
export const bitgetClientOrderIdRule = patternClientOrderIdRule('Bitget', /^[.A-Z:/a-z0-9_-]{1,32}$/, {
  // Bitget never says a resting stop covers the whole position: the engine sends and reads one by this
  // prefix (TEAL-1189). Auto SL's own tag overwrites it, so its stops keep a size.
  mint: (opts) =>
    (opts.type === OrderType.StopLoss || opts.type === OrderType.TakeProfit) && opts.amount === 0
      ? `tsfullpos${mintTsClientOrderId(25).slice(2)}`
      : mintTsClientOrderId(32),
  isHonorableShape: isStandaloneStopClientOrderShape,
});

export type PlacedOrderRef = {
  /** Venue order IDs exactly as `placeOrder` resolved them. */
  readonly orderIds: string[];
  /** The client order ID sent on the native order — the caller's value, verbatim. */
  readonly clientOrderId: string;
};

export type ClientOrderIdPlaceOrderOpts = PlaceOrderOpts & { readonly clientOrderId: string };

/**
 * What a cancel+replace `updateOrder` resolves to: the replacement's venue
 * order IDs, plus the client order ID the replacement went out with. It is
 * still a `string[]`, so callers reading `result[0]` are unaffected; the ID is
 * what identifies the replacement when the venue answers without an order ID
 * (Hyperliquid positional TP/SL, `"waitingForTrigger"`).
 */
export type ReplacementOrderIds = string[] & { readonly clientOrderId?: string };

export const withReplacementClientOrderId = (orderIds: string[], clientOrderId: string): ReplacementOrderIds =>
  Object.assign(orderIds, { clientOrderId });

export const replacementClientOrderIdOf = (orderIds: unknown): string | undefined => {
  if (orderIds === null || (typeof orderIds !== 'object' && typeof orderIds !== 'function') || !('clientOrderId' in orderIds))
    return undefined;
  const clientOrderId = orderIds.clientOrderId;
  return typeof clientOrderId === 'string' && clientOrderId ? clientOrderId : undefined;
};

/** `updateOrder`'s result across a worker bridge, where array properties may not survive. */
export type WorkerOrderIds = { orderIds: string[]; clientOrderId?: string };

/** A copy with the sizes the original carries. */
const copyIds = <T>(ids: readonly T[]): T[] =>
  withSentSizes(withRoundedSizes([...ids], roundedSizesOf(ids)), sentSizesOf(ids));

export const encodeWorkerOrderIds = (orderIds: string[]): WorkerOrderIds => {
  const clientOrderId = replacementClientOrderIdOf(orderIds);
  return {
    orderIds: copyIds(orderIds),
    ...(clientOrderId ? { clientOrderId } : {}),
  };
};

const invalidWorkerOrderIds = (orderIds: readonly unknown[] | undefined, clientOrderId: unknown): never => {
  const message = 'Invalid worker amendment result; reconcile before retrying';
  const partialOrderIds = orderIds?.filter((id): id is string => typeof id === 'string') ?? [];
  throw Object.assign(new ExchangeError(message, {
    message, kind: 'internal', outcome: 'unknown', partial: { orderIds: partialOrderIds },
  }), {
    command: 'updateOrder',
    ...(typeof clientOrderId === 'string' && clientOrderId ? { clientOrderId } : {}),
  });
};

/** The write already ran: malformed replies retain known IDs and never prove NotSent. */
export const decodeWorkerOrderIds = (result: unknown): ReplacementOrderIds => {
  if (result === null || typeof result !== 'object' || Array.isArray(result))
    return invalidWorkerOrderIds(undefined, undefined);
  const rawIds = 'orderIds' in result ? result.orderIds : undefined;
  const clientOrderId = 'clientOrderId' in result ? result.clientOrderId : undefined;
  const orderIds: unknown[] | undefined = Array.isArray(rawIds)
    ? copyIds(rawIds)
    : undefined;
  if (!orderIds || !orderIds.every((id): id is string => typeof id === 'string')
    || (clientOrderId !== undefined && typeof clientOrderId !== 'string'))
    return invalidWorkerOrderIds(orderIds, clientOrderId);
  return clientOrderId ? withReplacementClientOrderId(orderIds, clientOrderId) : orderIds;
};

/**
 * No venue sets `definitive` true (TEAL-43): no venue bounds when an accepted order
 * shows up, and a refusal row may be another send's that reused the client ID.
 * `ended` is that unfilled row (Phemex only): evidence only to a caller who knows its order ID.
 */
export type ClientOrderLookup =
  | { found: true; order: Order }
  | { found: false; definitive: boolean; ended?: Order };

// Where mappers put the venue's client ID on `info` (CLIENT_ORDER_IDS.md); `c` is Binance/BingX/Bitrue WS.
const CLIENT_ID_INFO_FIELDS = [
  'clOrdId',
  'clientOrderId',
  'orderLinkId',
  'clientOid',
  'clOrdID',
  'c',
  'client_id',
  'client_order_id',
  'clientId',
] as const;

// Venues default unset IDs to '', 0 or the string "undefined"; none of those is an ID.
const sameClientOrderId = (value: unknown, clientOrderId: string) =>
  value !== undefined && value !== null && String(value) === clientOrderId;

/** Whether a mapped order carries `clientOrderId`, wherever its venue puts it. */
export const orderCarriesClientOrderId = (order: Order, clientOrderId: string): boolean => {
  if (!clientOrderId || clientOrderId === '0' || clientOrderId === 'undefined') return false;
  if (order.id === clientOrderId || order.parentId === clientOrderId || order.clientOrderId === clientOrderId) {
    return true;
  }
  const info = order.info as Record<string, unknown> | undefined;
  return !!info && CLIENT_ID_INFO_FIELDS.some((field) => sameClientOrderId(info[field], clientOrderId));
};

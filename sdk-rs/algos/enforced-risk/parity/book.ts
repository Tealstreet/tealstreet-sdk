import type { Order, PositionSide } from '@tealstreet/safe-cex/src/types';
import type {
  EnforcedRiskBook,
  EnforcedRiskEntryStopReplacement,
  EnforcedRiskFill,
  EnforcedRiskWorkingEntry,
} from '../../../../packages/script-api-core/src/order/enforcedRisk';

/**
 * A book as data: everything but the hooks, which are tables keyed by order id (an extra entry's
 * reservation by its index). `tests/parity/book.rs` builds the Rust book with the same rules, so a
 * hook miss means the same thing on both sides: `nativeRemaining` falls back to `remaining`.
 */
export interface BookSpec extends Omit<
  EnforcedRiskBook,
  | 'nativeRemaining'
  | 'bracketStopOf'
  | 'knownStopsOf'
  | 'bracketUnreadOf'
  | 'legOf'
  | 'worstFillOf'
  | 'entryStopReplacementOf'
  | 'reservationOf'
> {
  readonly hooks: {
    readonly nativeRemaining: Record<string, number>;
    readonly bracketStopOf?: Record<string, number | null>;
    readonly knownStopsOf?: Record<string, readonly number[]>;
    readonly bracketUnreadOf?: Record<string, boolean>;
    readonly legOf?: Record<string, PositionSide>;
    readonly worstFillOf?: Record<string, EnforcedRiskFill>;
    readonly entryStopReplacementOf?: Record<string, EnforcedRiskEntryStopReplacement>;
    /** Index into `extraEntries` -> reservation. Looked up by the entry object itself, as hosts do. */
    readonly reservationOf?: readonly { readonly index: number; readonly sendId: string; readonly orderId?: string }[];
  };
}

const has = <T>(table: Record<string, T>, key: string) => Object.hasOwn(table, key);

export const buildBook = (spec: BookSpec): EnforcedRiskBook => {
  const { hooks, ...data } = spec;
  const book: { -readonly [K in keyof EnforcedRiskBook]: EnforcedRiskBook[K] } = {
    ...data,
    nativeRemaining: (order: Order) =>
      has(hooks.nativeRemaining, order.id) ? hooks.nativeRemaining[order.id] : order.remaining,
  };
  const { bracketStopOf, knownStopsOf, bracketUnreadOf, legOf, worstFillOf, entryStopReplacementOf, reservationOf } =
    hooks;
  if (bracketStopOf) book.bracketStopOf = (o) => (has(bracketStopOf, o.id) ? bracketStopOf[o.id] : undefined);
  if (knownStopsOf) book.knownStopsOf = (o) => (has(knownStopsOf, o.id) ? knownStopsOf[o.id] : undefined);
  if (bracketUnreadOf) book.bracketUnreadOf = (o) => (has(bracketUnreadOf, o.id) ? bracketUnreadOf[o.id] : false);
  if (legOf) book.legOf = (o) => (has(legOf, o.id) ? legOf[o.id] : undefined);
  if (worstFillOf) book.worstFillOf = (o) => (has(worstFillOf, o.id) ? worstFillOf[o.id] : undefined);
  if (entryStopReplacementOf) {
    book.entryStopReplacementOf = (o) => (has(entryStopReplacementOf, o.id) ? entryStopReplacementOf[o.id] : undefined);
  }
  if (reservationOf) {
    const byEntry = new Map<EnforcedRiskWorkingEntry, { sendId: string; orderId?: string }>();
    for (const { index, sendId, orderId } of reservationOf) {
      const entry = spec.extraEntries?.[index];
      if (entry) byEntry.set(entry, orderId === undefined ? { sendId } : { sendId, orderId });
    }
    book.reservationOf = (entry) => byEntry.get(entry);
  }
  return book;
};

/** Keep the seeded Auto SL parity cases on the same legacy tick bound as the Rust harness. */
export const buildLegacyAutoStopBook = (spec: BookSpec): EnforcedRiskBook =>
  buildBook({
    ...spec,
    policy: spec.policy.kind === 'enforced' ? { ...spec.policy, minStopDistancePct: 2 ** -1022 } : spec.policy,
  });

const pick = (value: object | undefined, keys: readonly string[]) =>
  value === undefined
    ? undefined
    : Object.fromEntries(keys.filter((key) => Object.hasOwn(value, key)).map((key) => [key, (value as never)[key]]));

// The fields the policy reads, which are the fields the Rust types model; anything else rides along untouched.
const ORDER_KEYS = ['id', 'parentId', 'status', 'symbol', 'type', 'side', 'price', 'amount', 'filled', 'remaining'];
const ORDER_TAIL = ['reduceOnly', 'close', 'clientOrderId', 'lastUpdate', 'takeProfit', 'stopLoss'];
const POSITION_KEYS = ['symbol', 'side', 'entryPrice', 'notional', 'contracts', 'positionMode'];
const MARKET_KEYS = [
  'symbol',
  'base',
  'quote',
  'precision',
  'contractSize',
  'isInverse',
  'isSpot',
  'option',
  'takerFee',
];

export const orderOut = (order: Order) => ({
  ...pick(order, [...ORDER_KEYS, ...ORDER_TAIL]),
  ...(order.extra && { extra: pick(order.extra, ['stopScope', 'conditionalOrderPrice']) }),
});

/**
 * A book as an output: its data, and each present hook evaluated over its own orders (by position)
 * and extra entries, so a hook the code under test installed or wrapped is compared by behaviour.
 */
export const bookOut = (book: EnforcedRiskBook) => {
  const {
    nativeRemaining,
    bracketStopOf,
    knownStopsOf,
    bracketUnreadOf,
    legOf,
    worstFillOf,
    entryStopReplacementOf,
    reservationOf,
    ...data
  } = book;
  const over = <T>(hook: ((order: Order) => T) | undefined) =>
    hook === undefined ? undefined : book.orders.map((order) => ({ value: hook(order) }));
  return {
    ...data,
    ctx: {
      ...data.ctx,
      market: {
        ...pick(data.ctx.market, MARKET_KEYS),
        ...(data.ctx.market.info && { info: pick(data.ctx.market.info, ['isQuanto']) }),
      },
    },
    positions: data.positions.map((position) => ({
      ...pick(position, POSITION_KEYS),
      // `contractsNative: null` and absent both mean no native evidence; Rust holds them as one
      ...(position.extra && {
        extra: position.extra.contractsNative == null ? {} : { contractsNative: position.extra.contractsNative },
      }),
    })),
    orders: data.orders.map(orderOut),
    hooks: {
      nativeRemaining: book.orders.map((order) => nativeRemaining(order)),
      bracketStopOf: over(bracketStopOf),
      knownStopsOf: over(knownStopsOf),
      bracketUnreadOf: over(bracketUnreadOf),
      legOf: over(legOf),
      worstFillOf: over(worstFillOf),
      entryStopReplacementOf: over(entryStopReplacementOf),
      reservationOf:
        reservationOf === undefined
          ? undefined
          : (book.extraEntries ?? []).map((entry) => ({ value: reservationOf(entry) })),
    },
  };
};

import type { PlaceOrderOpts } from '../../types';

import { ExchangeError } from '@tealstreet/safe-cex-wasm/host';
import { OrderType } from '../../types';

/**
 * Whether the account's rows and prices may price or size a write: undefined while they are too
 * old, else a number that changes each time they became too old and were read again.
 */
export type AccountDataSource = () => number | undefined;

const CANCELS: ReadonlySet<string> = new Set([
  'cancelOrders',
  'cancelSymbolOrders',
  'cancelAllOrders',
  'nukeOrders',
  'scheduleCancel',
]);

/** What a plain limit may carry: nothing here is worked out from the account or a market price. */
const PLAIN_LIMIT_FIELDS: ReadonlySet<string> = new Set([
  'symbol',
  'type',
  'side',
  'amount',
  'price',
  'reduceOnly',
  'timeInForce',
  'clientOrderId',
  'maxSlippagePct',
  'triggerType',
  'tpTriggerType',
  'slTriggerType',
]);

const isPlainLimit = (order: PlaceOrderOpts): boolean =>
  order.type === OrderType.Limit &&
  Number(order.price) > 0 &&
  order.amount > 0 &&
  Object.entries(order).every(([field, value]) => !value || PLAIN_LIMIT_FIELDS.has(field));

/** A cancel only takes risk away, and a plain limit never fills at a worse price than the caller gave. */
const needsCurrentData = (method: string, args: unknown[]): boolean => {
  if (CANCELS.has(method)) return false;
  if (method === 'placeOrders') return !(args[0] as PlaceOrderOpts[]).every(isPlainLimit);
  if (method === 'placeOrder' || method === 'placeOrderWithClientOrderId')
    return !isPlainLimit(args[0] as PlaceOrderOpts);
  return true;
};

/** A check that throws once the data this write started with is no longer the data at hand; none if it needs none. */
export const captureAccountData = (
  source: AccountDataSource,
  method: string,
  args: unknown[],
): (() => void) | undefined => {
  if (!needsCurrentData(method, args)) return undefined;
  const started = source();
  return () => {
    if (started !== undefined && source() === started) return;
    const message = 'Not sent: prices and positions may be old after a pause. Try again once they have updated.';
    throw new ExchangeError(message, { message, kind: 'timeout', outcome: 'notSent' });
  };
};

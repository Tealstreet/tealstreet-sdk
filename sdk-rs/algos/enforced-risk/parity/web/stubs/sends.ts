import type { Order } from '@tealstreet/safe-cex/src/types';

import { answered } from './world';

/** The venue writes the maintainer makes (`submitOrderAmend`, `createStopLossOrder`, `cancelOrders`), logged. */
export const submitOrderAmend = (
  _account: string,
  { order, update }: { order: Order; update: { price?: number; amount?: number } },
): Promise<string[]> => answered('amend', { ids: [order.id], ...update });

export const createStopLossOrder = (
  _symbol: string,
  _account: string,
  _side: string,
  { price, amount }: { price: number; amount: number },
): Promise<string[]> => answered('place', { ids: [], price, amount });

export const cancelOrders = async (_account: string, orders: Order[]): Promise<void> => {
  await answered('cancel', { ids: orders.map((o) => o.id) });
};

export const captureOrderAmendIntent = (_account: string, order: { id: string }) => ({ id: order.id });

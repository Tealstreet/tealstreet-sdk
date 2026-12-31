import type { PlaceOrderOpts } from '../types';

import { canOnlyReduce } from '@tealstreet/math/src/canOnlyReduce';
import { OrderSide, OrderType } from '../types';

const EXITS: readonly OrderType[] = [OrderType.StopLoss, OrderType.TakeProfit, OrderType.TrailingStopLoss];

export type ReducingOrder = Pick<PlaceOrderOpts, 'type' | 'reduceOnly' | 'close'> &
  Partial<Pick<PlaceOrderOpts, 'side' | 'price' | 'triggerPrice' | 'stopLoss' | 'takeProfit'>>;

/** A stop loss and a take profit on one conditional order with no price or trigger of its own. */
const isLinkedExitPair = (order: ReducingOrder): boolean =>
  order.type === OrderType.Conditional &&
  order.price === undefined &&
  order.triggerPrice === undefined &&
  !!order.stopLoss &&
  !!order.takeProfit;

/** `canOnlyReduce` for an order at hand, on a market that `isSpot` or not. */
export const onlyReduces = (order: ReducingOrder, isSpot?: boolean): boolean =>
  canOnlyReduce(
    !!(order.reduceOnly || order.close),
    EXITS.includes(order.type) || isLinkedExitPair(order),
    isSpot === true,
    order.side === OrderSide.Sell,
  );

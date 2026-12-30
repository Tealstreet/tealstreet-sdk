import type { Execution, Market } from '@tealstreet/safe-cex/src/types';

/**
 * One past fill's size in the unit orders are placed in. On an inverse market only OKX's fills come
 * in coins; every other engine passes on the contracts the venue reports.
 */
export const nativeFillQty = (
  { qty, price }: Pick<Execution, 'qty' | 'price'>,
  market: Pick<Market, 'contractSize' | 'isInverse'>,
  exchangeName: string,
): number => {
  const contractSize = market.contractSize || 1;
  if (!market.isInverse) return qty / contractSize;
  return exchangeName.startsWith('okx') ? (qty * price) / contractSize : qty;
};

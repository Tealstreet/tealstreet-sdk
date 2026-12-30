import type { Execution, Market } from '@tealstreet/safe-cex/src/types';

/**
 * One past fill's size in the unit orders are placed in. On an inverse market only OKX's fills come
 * in coins; every other engine passes on the contracts the venue reports.
 *
 * NaN, meaning unknown, for an inverse fill without a finite price above 0. Never add that up as a size.
 */
export const nativeFillQty = (
  { qty, price }: Pick<Execution, 'qty' | 'price'>,
  market: Pick<Market, 'contractSize' | 'isInverse'>,
  exchangeName: string,
): number => {
  const contractSize = market.contractSize || 1;
  if (!market.isInverse) return qty / contractSize;
  if (!(price > 0 && Number.isFinite(price))) return NaN;
  return exchangeName.startsWith('okx') ? (qty * price) / contractSize : qty;
};
